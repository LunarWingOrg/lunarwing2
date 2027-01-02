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
DEFAULT_MAX_AGE_DAYS = 14
DEFAULT_RETRY_BACKOFF = 1.5
DEFAULT_RATE_LIMIT_COOLDOWN = 30.0
DEFAULT_MAX_RPS = 2.0

CRATES_VERSIONS_API = "https://crates.io/api/v1/crates/{name}/versions"
CRATES_INDEX = "https://index.crates.io/{path}"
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

class ScannerError(Exception):
    """A fatal, non-recoverable scanner condition."""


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
        explicit = bool(re.search(r"[xX*]", token))
        if ecosystem == "cargo" and not explicit and operator in {"", "^", "="}:
            # Cargo reads a partial version as a caret requirement: "1.2" is
            # >=1.2.0, <2.0.0. Only an explicit wildcard ("1.*") narrows to
            # the component before it, which is npm's rule.
            lower = Version(
                int(wildcard.group(1)),
                int(wildcard.group(2) or 0),
                0,
            )
            _unused, upper = _caret_bounds(lower)
            return [(">=", lower), ("<", upper)]
        lower, upper = _expand_partial(wildcard, operator)
        return [(">=", lower), ("<", upper)]
    version = parse_semver(token)
    if version is None:
        return None
    if ecosystem == "go" and operator in {"", "="}:
        # A go.mod require line pins one exact version.
        return [("==", version)]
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


# --------------------------------------------------------------------------
# discovery
# --------------------------------------------------------------------------

CARGO_MANIFEST = "Cargo.toml"
CARGO_LOCK = "Cargo.lock"
NPM_MANIFEST = "package.json"
NPM_LOCKFILES = ("package-lock.json", "bun.lock")
GO_MOD = "go.mod"
PYTHON_REQUIREMENTS = re.compile(r"^requirements[\w.-]*\.txt$")
# Lock shapes this scanner deliberately does not parse; discovery still reports
# them so a coverage gap is visible instead of silent.
UNSUPPORTED_LOCKFILES = ("bun.lockb", "yarn.lock", "pnpm-lock.yaml", "npm-shrinkwrap.json")

CARGO_TABLES = {
    "dependencies": "normal",
    "dev-dependencies": "dev",
    "build-dependencies": "build",
}


@dataclasses.dataclass
class Declaration:
    """One manifest dependency edge."""

    name: str
    alias: str | None
    requirement: str | None
    kind: str
    source: str
    source_detail: str | None
    manifest: str
    table: str

    def to_json(self) -> dict:
        return {
            "name": self.name,
            "alias": self.alias,
            "requirement": self.requirement,
            "kind": self.kind,
            "source": self.source,
            "source_detail": self.source_detail,
            "manifest": self.manifest,
            "table": self.table,
        }


@dataclasses.dataclass
class LockedPackage:
    """One resolved package record taken from a lockfile."""

    name: str
    version: str
    source: str | None
    source_kind: str
    source_detail: str | None
    lockfile: str

    def to_json(self) -> dict:
        return {
            "name": self.name,
            "version": self.version,
            "source": self.source,
            "source_kind": self.source_kind,
            "source_detail": self.source_detail,
            "lockfile": self.lockfile,
        }


@dataclasses.dataclass
class Root:
    """A tracked first-party package root."""

    id: str
    ecosystem: str
    kind: str
    manifests: list[str] = dataclasses.field(default_factory=list)
    lockfiles: list[str] = dataclasses.field(default_factory=list)
    # Every tracked package file grouped into this root, including the member
    # manifests a Cargo workspace resolves through its own lockfile. The
    # report lists them so a reader can see nothing was silently dropped.
    grouped_files: list[str] = dataclasses.field(default_factory=list)
    owner: str | None = None
    deliverable: str | None = None
    notes: list[str] = dataclasses.field(default_factory=list)
    declarations: list[Declaration] = dataclasses.field(default_factory=list)
    locked: list[LockedPackage] = dataclasses.field(default_factory=list)
    local_patches: dict = dataclasses.field(default_factory=dict)

    def to_json(self) -> dict:
        return {
            "id": self.id,
            "ecosystem": self.ecosystem,
            "kind": self.kind,
            "owner": self.owner,
            "deliverable": self.deliverable,
            "manifests": sorted(self.manifests),
            "lockfiles": sorted(self.lockfiles),
            "grouped_files": sorted(self.grouped_files),
            "notes": sorted(self.notes),
            "local_patches": dict(sorted(self.local_patches.items())),
            "declaration_count": len(self.declarations),
            "locked_count": len(self.locked),
        }


def tracked_files(repo_root: pathlib.Path, files: Iterable[str] | None = None) -> list[str]:
    """Tracked repository-relative paths, sorted for determinism."""
    if files is not None:
        return sorted(files)
    result = subprocess.run(
        ["git", "ls-files"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise ScannerError(f"git ls-files failed: {result.stderr.strip()}")
    return sorted(result.stdout.splitlines())


def is_excluded(path: str) -> bool:
    if path.startswith(EXCLUDED_PREFIXES):
        return True
    segments = path.split("/")[:-1]
    return any(segment in EXCLUDED_SEGMENTS for segment in segments)


def classify(path: str) -> tuple[str, str] | None:
    """(ecosystem, role) for a tracked package file, or None."""
    name = path.rsplit("/", 1)[-1]
    if name == CARGO_MANIFEST:
        return ("cargo", "manifest")
    if name == CARGO_LOCK:
        return ("cargo", "lock")
    if name == NPM_MANIFEST:
        return ("npm", "manifest")
    if name in NPM_LOCKFILES:
        return ("npm", "lock")
    if name == GO_MOD:
        return ("go", "manifest")
    if PYTHON_REQUIREMENTS.match(name) or name == "pyproject.toml":
        return ("python", "manifest")
    return None


def directory_of(path: str) -> str:
    return path.rsplit("/", 1)[0] if "/" in path else "."


def group_package_files(files: Iterable[str]) -> tuple[dict, list[dict]]:
    """Group tracked package files into (ecosystem, directory) buckets."""
    groups: dict[tuple[str, str], dict[str, list[str]]] = {}
    gaps: list[dict] = []
    for path in files:
        if is_excluded(path):
            continue
        name = path.rsplit("/", 1)[-1]
        if name in UNSUPPORTED_LOCKFILES:
            gaps.append(
                {
                    "path": path,
                    "reason": f"{name} is not parsed by this scanner",
                }
            )
            continue
        info = classify(path)
        if info is None:
            continue
        ecosystem, role = info
        bucket = groups.setdefault((ecosystem, directory_of(path)), {"manifest": [], "lock": []})
        bucket[role].append(path)
    return groups, gaps


def load_toml(path: pathlib.Path) -> dict:
    try:
        with path.open("rb") as stream:
            return tomllib.load(stream)
    except OSError as error:
        raise ScannerError(f"cannot read {path}: {error}") from error
    except tomllib.TOMLDecodeError as error:
        raise ScannerError(f"{path} is not valid TOML: {error}") from error


def load_json(path: pathlib.Path) -> dict:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise ScannerError(f"cannot read {path}: {error}") from error
    try:
        return json.loads(text)
    except json.JSONDecodeError as error:
        raise ScannerError(f"{path} is not valid JSON: {error}") from error


def workspace_members(repo_root: pathlib.Path, manifest: str, data: dict) -> list[str]:
    """Tracked member directories declared by a Cargo workspace manifest."""
    workspace = data.get("workspace")
    if not isinstance(workspace, dict):
        return []
    members = workspace.get("members") or []
    excluded = {
        _normalize_relative(member)
        for member in (workspace.get("exclude") or [])
        if isinstance(member, str)
    }
    base = directory_of(manifest)
    found: set[str] = set()
    for member in members:
        if not isinstance(member, str):
            continue
        pattern = member.strip()
        if not pattern:
            continue
        for candidate in _expand_member(repo_root, base, pattern):
            relative = _normalize_relative(candidate)
            if relative in excluded:
                continue
            if (repo_root / relative / CARGO_MANIFEST).is_file():
                found.add(relative)
    return sorted(found)


def _normalize_relative(path: str) -> str:
    parts: list[str] = []
    for part in path.replace("\\", "/").split("/"):
        if part in {"", "."}:
            continue
        if part == "..":
            if not parts:
                return "."
            parts.pop()
            continue
        parts.append(part)
    return "/".join(parts) or "."


def _expand_member(repo_root: pathlib.Path, base: str, pattern: str) -> list[str]:
    if any(character in pattern for character in "*?["):
        anchor = repo_root if base == "." else repo_root / base
        try:
            matches = sorted(anchor.glob(pattern))
        except (NotImplementedError, ValueError):
            return []
        return [
            str(match.relative_to(repo_root)).replace("\\", "/")
            for match in matches
            if match.is_dir()
        ]
    prefix = "" if base == "." else base
    return [f"{prefix}/{pattern}".lstrip("/") if prefix else pattern]


# --------------------------------------------------------------------------
# manifest and lockfile parsing
# --------------------------------------------------------------------------


def cargo_source_kind(source: str | None) -> tuple[str, str | None]:
    if source is None:
        return ("path", None)
    if source.startswith("registry+"):
        return ("registry", source)
    if source.startswith("git+"):
        return ("git", source)
    if source.startswith("sparse+"):
        return ("registry", source)
    return ("other", source)


def parse_cargo_lock(repo_root: pathlib.Path, lockfile: str) -> list[LockedPackage]:
    data = load_toml(repo_root / lockfile)
    packages: list[LockedPackage] = []
    for entry in data.get("package", []) or []:
        if not isinstance(entry, dict):
            continue
        name = entry.get("name")
        version = entry.get("version")
        if not isinstance(name, str) or not isinstance(version, str):
            continue
        source = entry.get("source")
        source = source if isinstance(source, str) else None
        kind, detail = cargo_source_kind(source)
        packages.append(
            LockedPackage(
                name=name,
                version=version,
                source=source,
                source_kind=kind,
                source_detail=detail,
                lockfile=lockfile,
            )
        )
    return packages


def cargo_entry_fields(value: object) -> dict | None:
    """Normalize a manifest dependency entry into plain fields."""
    if isinstance(value, str):
        return {
            "name": None,
            "requirement": value,
            "source": "registry",
            "source_detail": None,
        }
    if not isinstance(value, dict):
        return None
    name = value.get("package")
    requirement = value.get("version")
    if value.get("path"):
        source, detail = "path", str(value["path"])
    elif value.get("git"):
        source, detail = "git", str(value["git"])
    elif value.get("workspace"):
        source, detail = "workspace", None
    else:
        source, detail = "registry", None
    return {
        "name": name if isinstance(name, str) else None,
        "requirement": requirement if isinstance(requirement, str) else None,
        "source": source,
        "source_detail": detail,
    }


def cargo_tables(data: dict) -> list[tuple[str, str, dict]]:
    """(table path, kind, table) for every dependency table in a manifest."""
    tables: list[tuple[str, str, dict]] = []
    for table_name, kind in CARGO_TABLES.items():
        table = data.get(table_name)
        if isinstance(table, dict):
            tables.append((table_name, kind, table))
    targets = data.get("target")
    if isinstance(targets, dict):
        for target_name, target in targets.items():
            if not isinstance(target, dict):
                continue
            for table_name, kind in CARGO_TABLES.items():
                table = target.get(table_name)
                if isinstance(table, dict):
                    tables.append((f"target.{target_name}.{table_name}", kind, table))
    workspace = data.get("workspace")
    if isinstance(workspace, dict):
        for table_name, kind in CARGO_TABLES.items():
            table = workspace.get(table_name)
            if isinstance(table, dict):
                tables.append((f"workspace.{table_name}", kind, table))
    return tables


def workspace_dependency_index(
    repo_root: pathlib.Path, manifest: str
) -> dict[str, object]:
    """Nearest ancestor `[workspace.dependencies]` entries for this manifest."""
    directory = directory_of(manifest)
    parts = [] if directory == "." else directory.split("/")
    while True:
        candidate = "/".join(parts + [CARGO_MANIFEST]) if parts else CARGO_MANIFEST
        if (repo_root / candidate).is_file():
            data = load_toml(repo_root / candidate)
            workspace = data.get("workspace")
            if isinstance(workspace, dict):
                for table_name in CARGO_TABLES:
                    table = workspace.get(table_name)
                    if isinstance(table, dict):
                        return dict(table)
                return {}
        if not parts:
            return {}
        parts.pop()


def parse_cargo_manifest(
    repo_root: pathlib.Path, manifest: str, data: dict
) -> list[Declaration]:
    declarations: list[Declaration] = []
    inherited = workspace_dependency_index(repo_root, manifest)
    for table_path, kind, table in cargo_tables(data):
        for key, value in table.items():
            if not isinstance(key, str):
                continue
            fields = cargo_entry_fields(value)
            if fields is None:
                continue
            name = fields["name"] or key
            requirement = fields["requirement"]
            source = fields["source"]
            detail = fields["source_detail"]
            if source == "workspace":
                parent = inherited.get(name)
                parent_fields = cargo_entry_fields(parent) if parent is not None else None
                if parent_fields is not None:
                    requirement = parent_fields["requirement"]
                    source = parent_fields["source"]
                    detail = parent_fields["source_detail"]
            declarations.append(
                Declaration(
                    name=name,
                    alias=key if fields["name"] else None,
                    requirement=requirement,
                    kind=kind,
                    source=source,
                    source_detail=detail,
                    manifest=manifest,
                    table=f"{table_path}.{key}",
                )
            )
    return declarations


def parse_npm_manifest(repo_root: pathlib.Path, manifest: str) -> list[Declaration]:
    data = load_json(repo_root / manifest)
    declarations: list[Declaration] = []
    tables = {
        "dependencies": "normal",
        "devDependencies": "dev",
        "optionalDependencies": "optional",
        "peerDependencies": "peer",
    }
    for table_name, kind in tables.items():
        table = data.get(table_name)
        if not isinstance(table, dict):
            continue
        for name, requirement in table.items():
            if not isinstance(name, str) or not isinstance(requirement, str):
                continue
            source, detail, resolved_name = npm_requirement_source(requirement, name)
            declarations.append(
                Declaration(
                    name=resolved_name,
                    alias=name if resolved_name != name else None,
                    requirement=requirement,
                    kind=kind,
                    source=source,
                    source_detail=detail,
                    manifest=manifest,
                    table=f"{table_name}.{name}",
                )
            )
    return declarations


def npm_requirement_source(requirement: str, name: str) -> tuple[str, str | None, str]:
    """(source, detail, resolved package name) for an npm range."""
    text = requirement.strip()
    if text.startswith("npm:"):
        rest = text[4:]
        at = rest.rfind("@")
        if at > 0:
            return ("registry", rest[at + 1:], rest[:at])
        return ("registry", rest, name)
    if text.startswith("workspace:"):
        return ("workspace", text, name)
    if text.startswith(("file:", "link:")):
        return ("path", text, name)
    if text.startswith(("git+", "git:", "github:", "http:", "https:")) or "/" in text:
        return ("git", text, name)
    return ("registry", None, name)


def parse_npm_lock(repo_root: pathlib.Path, lockfile: str) -> list[LockedPackage]:
    path = repo_root / lockfile
    name = lockfile.rsplit("/", 1)[-1]
    if name == "bun.lock":
        return _parse_bun_lock(path, lockfile)
    data = load_json(path)
    packages: list[LockedPackage] = []
    entries = data.get("packages")
    if isinstance(entries, dict):
        for key, value in entries.items():
            if not isinstance(key, str) or not key or not isinstance(value, dict):
                continue
            version = value.get("version")
            if not isinstance(version, str):
                continue
            package_name = key.rsplit("node_modules/", 1)[-1]
            resolved = value.get("resolved")
            source_kind = "registry"
            if isinstance(resolved, str) and not resolved.startswith("https://registry.npmjs.org"):
                source_kind = "git" if "git" in resolved else "other"
            elif value.get("link"):
                source_kind = "path"
            packages.append(
                LockedPackage(
                    name=package_name,
                    version=version,
                    source=resolved if isinstance(resolved, str) else None,
                    source_kind=source_kind,
                    source_detail=resolved if isinstance(resolved, str) else None,
                    lockfile=lockfile,
                )
            )
    return packages


def _parse_bun_lock(path: pathlib.Path, lockfile: str) -> list[LockedPackage]:
    """Bun's text lock is JSONC: parse it with comments/trailing commas removed."""
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise ScannerError(f"cannot read {path}: {error}") from error
    stripped = re.sub(r"^\s*//.*$", "", text, flags=re.MULTILINE)
    stripped = re.sub(r",(\s*[}\]])", r"\1", stripped)
    try:
        data = json.loads(stripped)
    except json.JSONDecodeError as error:
        raise ScannerError(f"{path} is not a parseable bun.lock: {error}") from error
    packages: list[LockedPackage] = []
    entries = data.get("packages")
    if not isinstance(entries, dict):
        return packages
    for key, value in entries.items():
        if not isinstance(key, str) or not isinstance(value, list) or not value:
            continue
        descriptor = value[0]
        if not isinstance(descriptor, str):
            continue
        package_name, version = _split_descriptor(descriptor, key)
        if version is None:
            continue
        source_kind = "git" if "github.com" in descriptor or "://" in descriptor else "registry"
        packages.append(
            LockedPackage(
                name=package_name,
                version=version,
                source=None if source_kind == "registry" else descriptor,
                source_kind=source_kind,
                source_detail=None if source_kind == "registry" else descriptor,
                lockfile=lockfile,
            )
        )
    return packages


def _split_descriptor(descriptor: str, fallback_name: str) -> tuple[str, str | None]:
    at = descriptor.rfind("@")
    if at <= 0:
        return (fallback_name, None)
    return (descriptor[:at], descriptor[at + 1:] or None)


# --------------------------------------------------------------------------
# Go and Python manifests
# --------------------------------------------------------------------------

GO_REQUIRE_LINE = re.compile(
    r"^\s*(?P<module>[^\s]+)\s+(?P<version>v[^\s]+)(?P<comment>\s*//.*)?$"
)


def parse_go_mod(repo_root: pathlib.Path, manifest: str) -> list[Declaration]:
    try:
        text = (repo_root / manifest).read_text(encoding="utf-8")
    except OSError as error:
        raise ScannerError(f"cannot read {manifest}: {error}") from error
    declarations: list[Declaration] = []
    in_block = False
    for raw_line in text.splitlines():
        line = raw_line.split("//")[0].strip() if raw_line.strip().startswith("//") else raw_line
        stripped = line.strip()
        if not stripped:
            continue
        if stripped.startswith("require ("):
            in_block = True
            continue
        if in_block and stripped == ")":
            in_block = False
            continue
        entry = stripped
        if not in_block:
            if not stripped.startswith("require "):
                continue
            entry = stripped[len("require "):].strip()
        match = GO_REQUIRE_LINE.match(entry)
        if not match:
            continue
        comment = match.group("comment") or ""
        kind = "indirect" if "indirect" in comment else "normal"
        declarations.append(
            Declaration(
                name=match.group("module"),
                alias=None,
                requirement=match.group("version"),
                kind=kind,
                source="registry",
                source_detail=None,
                manifest=manifest,
                table="require",
            )
        )
    return declarations


PYTHON_OPTION_PREFIXES = ("-", "--")
PIP_DIRECTIVES: dict[str, list[dict]] = {}


def parse_requirements(repo_root: pathlib.Path, manifest: str) -> list[Declaration]:
    try:
        text = (repo_root / manifest).read_text(encoding="utf-8")
    except OSError as error:
        raise ScannerError(f"cannot read {manifest}: {error}") from error
    declarations: list[Declaration] = []
    directives: list[dict] = []
    for number, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.split(" #", 1)[0].strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith(PYTHON_OPTION_PREFIXES):
            # `-r other.txt` and friends are pip directives, not dependencies.
            # The referenced file is its own tracked root and is scanned.
            directives.append(
                {
                    "manifest": manifest,
                    "line": number,
                    "directive": line,
                }
            )
            continue
        declaration = _python_declaration(line, manifest, "requirements")
        if declaration is not None:
            declarations.append(declaration)
    PIP_DIRECTIVES.setdefault(manifest, []).extend(directives)
    return declarations


def _python_declaration(line: str, manifest: str, table: str) -> Declaration | None:
    text, _, marker = line.partition(";")
    text = text.strip()
    if not text:
        return None
    match = re.match(
        r"^(?P<name>[A-Za-z0-9][A-Za-z0-9._-]*)\s*(?P<extras>\[[^\]]*\])?\s*(?P<spec>.*)$",
        text,
    )
    if not match:
        return None
    spec = (match.group("spec") or "").strip() or None
    source, detail = ("registry", None)
    if spec and spec.startswith("@"):
        source, detail = ("other", spec)
        spec = None
    if spec and spec.startswith(("git+", "http:", "https:")):
        source, detail = ("git", spec)
        spec = None
    return Declaration(
        name=match.group("name"),
        alias=None,
        requirement=spec,
        kind="normal",
        source=source,
        source_detail=detail if marker.strip() == "" else _join_detail(detail, f"marker: {marker.strip()}"),
        manifest=manifest,
        table=table,
    )


def _join_detail(detail: str | None, extra: str) -> str:
    return f"{detail}; {extra}" if detail else extra


def parse_pyproject(repo_root: pathlib.Path, manifest: str) -> list[Declaration]:
    data = load_toml(repo_root / manifest)
    project = data.get("project")
    if not isinstance(project, dict):
        return []
    declarations: list[Declaration] = []
    for entry in project.get("dependencies") or []:
        if isinstance(entry, str):
            declaration = _python_declaration(entry, manifest, "project.dependencies")
            if declaration is not None:
                declarations.append(declaration)
    optional = project.get("optional-dependencies")
    if isinstance(optional, dict):
        for group, entries in optional.items():
            if not isinstance(entries, list):
                continue
            for entry in entries:
                if not isinstance(entry, str):
                    continue
                declaration = _python_declaration(
                    entry, manifest, f"project.optional-dependencies.{group}"
                )
                if declaration is not None:
                    declaration.kind = "optional"
                    declarations.append(declaration)
    return declarations


# --------------------------------------------------------------------------
# root assembly
# --------------------------------------------------------------------------

PATCH_TABLES = ("patch.crates-io", "patch")


def discover_roots(
    repo_root: pathlib.Path,
    files: Iterable[str] | None = None,
    owners: dict[str, dict] | None = None,
) -> tuple[list[Root], list[dict]]:
    """Every tracked first-party package root, plus recorded coverage gaps."""
    tracked = tracked_files(repo_root, files)
    groups, gaps = group_package_files(tracked)
    owners = owners if owners is not None else load_deliverable_owners(repo_root)
    manifests: dict[str, dict] = {}
    for (ecosystem, _directory), bucket in groups.items():
        if ecosystem != "cargo":
            continue
        for manifest in bucket["manifest"]:
            if not (repo_root / manifest).is_file():
                # `git ls-files` can name a file a sparse checkout or a
                # half-applied filter left out. Leave it ungrouped so the
                # report marks itself incomplete instead of failing with a
                # bare traceback.
                continue
            manifests[manifest] = load_toml(repo_root / manifest)
    member_dirs: dict[str, str] = {}
    for manifest, data in manifests.items():
        for member in workspace_members(repo_root, manifest, data):
            member_dirs.setdefault(member, manifest)
    roots: dict[tuple[str, str], Root] = {}
    for (ecosystem, directory), bucket in sorted(groups.items()):
        root = _root_for_bucket(ecosystem, directory, bucket, manifests, member_dirs)
        roots[(ecosystem, directory)] = root
    for root in roots.values():
        _populate_root(repo_root, root, manifests, owners)
    _attach_member_manifests(roots, member_dirs)
    return sorted(roots.values(), key=lambda item: (item.ecosystem, item.id)), gaps


def _attach_member_manifests(roots: dict, member_dirs: dict[str, str]) -> None:
    for member, workspace in member_dirs.items():
        owner = roots.get(("cargo", directory_of(workspace)))
        if owner is None:
            continue
        path = f"{member}/{CARGO_MANIFEST}"
        if path not in owner.grouped_files:
            owner.grouped_files.append(path)


def _root_for_bucket(
    ecosystem: str,
    directory: str,
    bucket: dict[str, list[str]],
    manifests: dict[str, dict],
    member_dirs: dict[str, str],
) -> Root:
    manifest_paths = sorted(bucket["manifest"])
    lockfiles = sorted(bucket["lock"])
    if ecosystem == "cargo" and directory in member_dirs and manifest_paths:
        member = member_dirs[directory]
        if not (manifests.get(manifest_paths[0]) or {}).get("workspace"):
            return Root(
                id=directory,
                ecosystem=ecosystem,
                kind="workspace-member",
                grouped_files=list(manifest_paths),
                notes=[f"member of {member}"],
            )
    kind = "root"
    if ecosystem == "cargo" and manifest_paths:
        data = manifests.get(manifest_paths[0]) or {}
        if _is_patch_manifest(data, directory):
            kind = "patch"
        elif data.get("workspace"):
            kind = "workspace"
    elif not manifest_paths:
        kind = "lock-only"
    root = Root(id=directory, ecosystem=ecosystem, kind=kind)
    root.manifests = manifest_paths
    root.lockfiles = lockfiles
    if manifest_paths:
        root.grouped_files = list(manifest_paths)
    return root


def _is_patch_manifest(data: dict, directory: str) -> bool:
    if "/patches/" not in f"/{directory}/":
        return False
    package = data.get("package")
    return isinstance(package, dict) and isinstance(package.get("name"), str)


def _populate_root(
    repo_root: pathlib.Path,
    root: Root,
    manifests: dict[str, dict],
    owners: dict[str, dict],
) -> None:
    if root.kind == "workspace-member":
        return
    absent = [path for path in root.manifests if not (repo_root / path).is_file()]
    if absent:
        root.manifests = [path for path in root.manifests if path not in absent]
        root.grouped_files = [path for path in root.grouped_files if path not in absent]
        root.notes.append(f"manifest absent from the checkout: {', '.join(sorted(absent))}")
        if not root.manifests and not root.lockfiles:
            return
    if root.ecosystem == "cargo":
        _populate_cargo_root(repo_root, root, manifests)
    elif root.ecosystem == "npm":
        for manifest in root.manifests:
            root.declarations.extend(parse_npm_manifest(repo_root, manifest))
        for lockfile in root.lockfiles:
            root.locked.extend(parse_npm_lock(repo_root, lockfile))
    elif root.ecosystem == "go":
        for manifest in root.manifests:
            root.declarations.extend(parse_go_mod(repo_root, manifest))
    elif root.ecosystem == "python":
        for manifest in root.manifests:
            if manifest not in root.grouped_files:
                root.grouped_files.append(manifest)
            if manifest.rsplit("/", 1)[-1] == "pyproject.toml":
                root.declarations.extend(parse_pyproject(repo_root, manifest))
            else:
                root.declarations.extend(parse_requirements(repo_root, manifest))
                for directive in PIP_DIRECTIVES.get(manifest, []):
                    root.notes.append(
                        f"pip directive at {manifest}:{directive['line']}: "
                        f"{directive['directive']}"
                    )
    for manifest in root.manifests:
        owner = owners.get(manifest)
        if owner:
            root.owner = owner.get("owner")
            root.deliverable = owner.get("name")


def _populate_cargo_root(
    repo_root: pathlib.Path, root: Root, manifests: dict[str, dict]
) -> None:
    root.local_patches = _patch_provenance(repo_root, root, manifests)
    if root.kind == "patch":
        _populate_patch_root(repo_root, root, manifests)
    for manifest in root.manifests:
        data = manifests.get(manifest)
        if data is None:
            data = load_toml(repo_root / manifest)
        root.declarations.extend(parse_cargo_manifest(repo_root, manifest, data))
    for lockfile in root.lockfiles:
        root.locked.extend(parse_cargo_lock(repo_root, lockfile))
    if not root.lockfiles and root.kind != "patch":
        root.notes.append("no lockfile: declarations are unlocked")
    if root.kind == "lock-only":
        root.notes.append("lockfile without a sibling manifest")


def _populate_patch_root(
    repo_root: pathlib.Path, root: Root, manifests: dict[str, dict]
) -> None:
    for manifest in root.manifests:
        data = manifests.get(manifest) or load_toml(repo_root / manifest)
        package = data.get("package") or {}
        name = package.get("name")
        version = package.get("version")
        if not isinstance(name, str) or not isinstance(version, str):
            continue
        note = (repo_root / directory_of(manifest) / "LUNARWING-PATCH.md").is_file()
        root.declarations.append(
            Declaration(
                name=name,
                alias=None,
                requirement=f"={version}",
                kind="patch-base",
                source="path",
                source_detail="LUNARWING-PATCH.md present" if note else "no LUNARWING-PATCH.md",
                manifest=manifest,
                table="package",
            )
        )


def _patch_provenance(
    repo_root: pathlib.Path, root: Root, manifests: dict[str, dict]
) -> dict[str, dict]:
    """[patch.*] overrides declared by this root's manifests."""
    provenance: dict[str, dict] = {}
    for manifest in root.manifests:
        data = manifests.get(manifest) or load_toml(repo_root / manifest)
        patch = data.get("patch")
        if not isinstance(patch, dict):
            continue
        for registry, entries in patch.items():
            if not isinstance(entries, dict):
                continue
            for name, value in entries.items():
                if not isinstance(name, str) or not isinstance(value, dict):
                    continue
                provenance[name] = {
                    "registry": registry,
                    "path": value.get("path"),
                    "git": value.get("git"),
                    "declared_in": manifest,
                    "patch_document": _patch_document(repo_root, manifest, value.get("path")),
                }
    return provenance


def _patch_document(repo_root: pathlib.Path, manifest: str, path: object) -> bool:
    if not isinstance(path, str):
        return False
    base = directory_of(manifest)
    prefix = "" if base == "." else base
    candidate = f"{prefix}/{path}".lstrip("/") if prefix else path
    return (repo_root / candidate / "LUNARWING-PATCH.md").is_file()


def load_deliverable_owners(repo_root: pathlib.Path) -> dict[str, dict]:
    """Manifest path -> deliverable record from .gitlab/deliverables.json."""
    path = repo_root / ".gitlab" / "deliverables.json"
    if not path.is_file():
        return {}
    data = load_json(path)
    owners: dict[str, dict] = {}
    for entry in data.get("deliverables", []) or []:
        if not isinstance(entry, dict):
            continue
        manifest = entry.get("manifest")
        if isinstance(manifest, str):
            owners[manifest] = entry
    return owners


# --------------------------------------------------------------------------
# registry clients
# --------------------------------------------------------------------------


class RegistryError(Exception):
    """A registry answer that cannot be trusted as a complete version list."""

    def __init__(self, kind: str, message: str) -> None:
        super().__init__(message)
        self.kind = kind


@dataclasses.dataclass
class FetcherTuning:
    """Rate limiting, retry and injection knobs for one fetcher."""

    timeout: float = DEFAULT_TIMEOUT
    retries: int = DEFAULT_RETRIES
    max_rps: float = DEFAULT_MAX_RPS
    backoff: float = DEFAULT_RETRY_BACKOFF
    cooldown: float = DEFAULT_RATE_LIMIT_COOLDOWN
    sleep: Callable[[float], None] = time.sleep
    clock: Callable[[], float] = time.monotonic
    opener: Callable[..., object] | None = None


class HttpFetcher:
    """Rate-limited JSON fetcher with bounded retries and typed failures."""

    def __init__(self, tuning: "FetcherTuning | None" = None) -> None:
        tuning = tuning or FetcherTuning()
        self.timeout = tuning.timeout
        self.retries = max(0, tuning.retries)
        self.backoff = tuning.backoff
        self.cooldown = tuning.cooldown
        self.min_interval = 0.0 if tuning.max_rps <= 0 else 1.0 / tuning.max_rps
        self._sleep = tuning.sleep
        self._clock = tuning.clock
        self._opener = tuning.opener or urllib.request.urlopen
        self._last_request = 0.0
        self.request_count = 0
        self._cooldown_until: dict[str, float] = {}
        self._current_host = ""

    def fetch_text(self, url: str) -> str:
        headers = {"User-Agent": USER_AGENT}
        self._current_host = self._host_of(url)
        self._wait_for_cooldown(self._current_host)
        self._current_host = self._host_of(url)
        self._wait_for_cooldown(self._current_host)
        last: RegistryError | None = None
        for attempt in range(self.retries + 1):
            self._throttle()
            self.request_count += 1
            try:
                request = urllib.request.Request(url, headers=headers)
                with self._opener(request, timeout=self.timeout) as response:
                    status = getattr(response, "status", 200)
                    body = response.read()
            except urllib.error.HTTPError as error:
                last = self._http_error(url, error)
                if error.code == 429:
                    self._respect_cooldown(self._current_host)
                if error.code in (429, 500, 502, 503, 504) and attempt < self.retries:
                    self._backoff(attempt, error)
                    continue
                raise last from error
            except (urllib.error.URLError, TimeoutError, OSError) as error:
                reason = getattr(error, "reason", error)
                last = RegistryError("network", f"{url}: {reason}")
                if attempt < self.retries:
                    self._backoff(attempt)
                    continue
                raise last from error
            if status == 429:
                self._respect_cooldown(self._current_host)
            if status in (429, 500, 502, 503, 504):
                last = RegistryError("http", f"{url}: HTTP {status}")
                if attempt < self.retries:
                    self._backoff(attempt)
                    continue
                raise last
            if status >= 400:
                raise RegistryError("http", f"{url}: HTTP {status}")
            try:
                return body.decode("utf-8")
            except UnicodeDecodeError as error:
                raise RegistryError("incomplete", f"{url}: undecodable body: {error}") from error
        raise last or RegistryError("http", f"{url}: no attempt succeeded")

    def _host_of(self, url: str) -> str:
        return urllib.parse.urlsplit(url).netloc

    def _wait_for_cooldown(self, host: str) -> None:
        until = self._cooldown_until.get(host)
        if until is None:
            return
        remaining = until - self._clock()
        if remaining > 0:
            self._sleep(min(remaining, 120.0))

    def _respect_cooldown(self, host: str) -> None:
        """Back off the whole host after a 429, not just the one request.

        A per-request retry keeps hammering a registry that has already said
        it is rate limiting, which turns one failure into hundreds.
        """
        self._cooldown_until[host] = self._clock() + self.cooldown

    def fetch_json(self, url: str, accept: str | None = None) -> object:
        headers = {"User-Agent": USER_AGENT, "Accept": accept or "application/json"}
        self._current_host = self._host_of(url)
        self._wait_for_cooldown(self._current_host)
        last: RegistryError | None = None
        for attempt in range(self.retries + 1):
            self._throttle()
            self.request_count += 1
            try:
                request = urllib.request.Request(url, headers=headers)
                with self._opener(request, timeout=self.timeout) as response:
                    status = getattr(response, "status", 200)
                    body = response.read()
            except urllib.error.HTTPError as error:
                last = self._http_error(url, error)
                if error.code == 429:
                    self._respect_cooldown(self._current_host)
                if error.code in (429, 500, 502, 503, 504) and attempt < self.retries:
                    self._backoff(attempt, error)
                    continue
                raise last from error
            except urllib.error.URLError as error:
                last = RegistryError("network", f"{url}: {error.reason}")
                if attempt < self.retries:
                    self._backoff(attempt)
                    continue
                raise last from error
            except (TimeoutError, OSError) as error:
                last = RegistryError("network", f"{url}: {error}")
                if attempt < self.retries:
                    self._backoff(attempt)
                    continue
                raise last from error
            if status == 429:
                self._respect_cooldown(self._current_host)
            if status in (429, 500, 502, 503, 504):
                last = RegistryError("http", f"{url}: HTTP {status}")
                if attempt < self.retries:
                    self._backoff(attempt)
                    continue
                raise last
            if status >= 400:
                raise RegistryError("http", f"{url}: HTTP {status}")
            return self._decode(url, body)
        raise last or RegistryError("http", f"{url}: no attempt succeeded")

    @staticmethod
    def _decode(url: str, body: bytes) -> object:
        try:
            return json.loads(body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise RegistryError("incomplete", f"{url}: undecodable body: {error}") from error

    @staticmethod
    def _http_error(url: str, error: urllib.error.HTTPError) -> RegistryError:
        if error.code == 429:
            return RegistryError("rate-limited", f"{url}: HTTP 429")
        if error.code == 404:
            return RegistryError("not-found", f"{url}: HTTP 404")
        return RegistryError("http", f"{url}: HTTP {error.code}")

    def _throttle(self) -> None:
        if self.min_interval <= 0:
            return
        elapsed = self._clock() - self._last_request
        if elapsed < self.min_interval:
            self._sleep(self.min_interval - elapsed)
        self._last_request = self._clock()

    def _backoff(self, attempt: int, error: Exception | None = None) -> None:
        delay = self.backoff * (2**attempt)
        retry_after = getattr(error, "headers", {}).get("Retry-After") if error else None
        if isinstance(retry_after, str) and retry_after.isdigit():
            delay = max(delay, min(float(retry_after), 60.0))
        self._sleep(delay)


@dataclasses.dataclass
class RegistryAnswer:
    """A registry's answer for one package name."""

    ecosystem: str
    name: str
    versions: list[str]
    latest: str | None
    total: int | None
    pages: int
    truncated: bool
    errors: list[dict]
    yanked: set[str] = dataclasses.field(default_factory=set)


def _sparse_index_path(name: str) -> str:
    """crates.io sparse-index path for a crate name."""
    lowered = name.lower()
    if len(lowered) == 1:
        return f"1/{lowered}"
    if len(lowered) == 2:
        return f"2/{lowered}"
    if len(lowered) == 3:
        return f"3/{lowered[0]}/{lowered}"
    return f"{lowered[:2]}/{lowered[2:4]}/{lowered}"


def crates_versions(fetcher: HttpFetcher, name: str) -> RegistryAnswer:
    """Every published crates.io version from the sparse index.

    The index serves one newline-delimited JSON document per crate, so a crate
    costs one request instead of one request per hundred versions. The API
    remains the fallback when the index is unreachable, so a single endpoint
    outage cannot turn into a silently empty inventory.
    """
    try:
        return _crates_from_index(fetcher, name)
    except RegistryError as error:
        if error.kind == "not-found":
            raise
        fallback = _crates_from_api(fetcher, name)
        fallback.errors.append(
            {
                "kind": "degraded",
                "message": (
                    f"{name}: sparse index failed ({error.kind}: {error}); "
                    "the answer came from the API fallback"
                ),
            }
        )
        return fallback


def _crates_from_index(fetcher: HttpFetcher, name: str) -> RegistryAnswer:
    payload = fetcher.fetch_text(CRATES_INDEX.format(path=_sparse_index_path(name)))
    collected: list[str] = []
    yanked: set[str] = set()
    for line in payload.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            entry = json.loads(line)
        except json.JSONDecodeError as error:
            raise RegistryError(
                "incomplete", f"{name}: sparse index line is not JSON: {error}"
            ) from error
        number = entry.get("vers") if isinstance(entry, dict) else None
        if not isinstance(number, str):
            raise RegistryError("incomplete", f"{name}: sparse index line has no version")
        collected.append(number)
        if entry.get("yanked") is True:
            yanked.add(number)
    if not collected:
        raise RegistryError("incomplete", f"{name}: sparse index returned no versions")
    return RegistryAnswer(
        ecosystem="cargo",
        name=name,
        versions=collected,
        latest=None,
        total=len(collected),
        pages=1,
        truncated=False,
        errors=[],
        yanked=yanked,
    )


def _crates_from_api(fetcher: HttpFetcher, name: str) -> RegistryAnswer:
    """Every published crates.io version, following the seek pagination."""
    url = CRATES_VERSIONS_API.format(name=name) + "?per_page=100"
    collected: list[str] = []
    yanked: set[str] = set()
    total: int | None = None
    pages = 0
    seen: set[str] = set()
    while url:
        if url in seen:
            raise RegistryError("incomplete", f"{name}: pagination loop at {url}")
        seen.add(url)
        payload = fetcher.fetch_json(url)
        if not isinstance(payload, dict) or not isinstance(payload.get("versions"), list):
            raise RegistryError("incomplete", f"{name}: response has no versions list")
        meta = payload.get("meta") if isinstance(payload.get("meta"), dict) else {}
        if total is None and isinstance(meta.get("total"), int):
            total = meta["total"]
        entries = payload["versions"]
        for entry in entries:
            if not isinstance(entry, dict):
                continue
            number = entry.get("num")
            if isinstance(number, str):
                collected.append(number)
                if entry.get("yanked") is True:
                    yanked.add(number)
        pages += 1
        next_page = meta.get("next_page")
        if not isinstance(next_page, str) or not next_page:
            url = ""
            continue
        if total is None:
            raise RegistryError("incomplete", f"{name}: paginated response without a total")
        if pages > 200:
            raise RegistryError("incomplete", f"{name}: pagination exceeded 200 pages")
        url = CRATES_VERSIONS_API.format(name=name) + next_page
    truncated = total is not None and len(collected) != total
    errors: list[dict] = []
    if truncated:
        errors.append(
            {
                "kind": "incomplete",
                "message": f"{name}: collected {len(collected)} of {total} versions",
            }
        )
    return RegistryAnswer(
        ecosystem="cargo",
        name=name,
        versions=collected,
        latest=None,
        total=total,
        pages=pages,
        truncated=truncated,
        errors=errors,
        yanked=yanked,
    )


def npm_versions(fetcher: HttpFetcher, name: str) -> RegistryAnswer:
    quoted = urllib.parse.quote(name, safe="@")
    payload = fetcher.fetch_json(
        NPM_PACKUMENT.format(name=quoted),
        accept="application/vnd.npm.install-v1+json",
    )
    if not isinstance(payload, dict) or not isinstance(payload.get("versions"), dict):
        raise RegistryError("incomplete", f"{name}: packument has no versions object")
    versions = [key for key in payload["versions"] if isinstance(key, str)]
    tags = payload.get("dist-tags")
    latest = tags.get("latest") if isinstance(tags, dict) else None
    if not isinstance(latest, str):
        raise RegistryError("incomplete", f"{name}: packument has no latest dist-tag")
    if latest not in versions:
        raise RegistryError(
            "incomplete", f"{name}: latest dist-tag {latest!r} is absent from versions"
        )
    return RegistryAnswer(
        ecosystem="npm",
        name=name,
        versions=versions,
        latest=latest,
        total=len(versions),
        pages=1,
        truncated=False,
        errors=[],
    )


def pypi_versions(fetcher: HttpFetcher, name: str) -> RegistryAnswer:
    payload = fetcher.fetch_json(PYPI_JSON.format(name=urllib.parse.quote(name)))
    if not isinstance(payload, dict) or not isinstance(payload.get("releases"), dict):
        raise RegistryError("incomplete", f"{name}: payload has no releases object")
    releases = payload["releases"]
    versions = [key for key in releases if isinstance(key, str)]
    if not versions:
        raise RegistryError("incomplete", f"{name}: releases object is empty")
    info = payload.get("info")
    latest = info.get("version") if isinstance(info, dict) else None
    if not isinstance(latest, str):
        raise RegistryError("incomplete", f"{name}: payload has no info.version")
    return RegistryAnswer(
        ecosystem="python",
        name=name,
        versions=versions,
        latest=latest,
        total=len(versions),
        pages=1,
        truncated=False,
        errors=[],
    )


def go_versions(fetcher: HttpFetcher, name: str) -> RegistryAnswer:
    """Module version list from the Go module proxy."""
    escaped = _go_escape(name)
    payload = fetcher.fetch_text(GO_PROXY_LIST.format(module=escaped))
    versions = [line.strip() for line in payload.splitlines() if line.strip()]
    # A module pinned by pseudo-version publishes no tagged version at all.
    # That is an answer, not a failure, so it is reported as undetermined
    # instead of failing the whole inventory.
    latest: str | None = None
    try:
        info = fetcher.fetch_json(GO_PROXY_LATEST.format(module=escaped))
        if isinstance(info, dict) and isinstance(info.get("Version"), str):
            latest = info["Version"]
    except RegistryError as error:
        if error.kind != "not-found":
            raise
    return RegistryAnswer(
        ecosystem="go",
        name=name,
        versions=versions,
        latest=latest,
        total=len(versions),
        pages=1,
        truncated=False,
        errors=[],
    )


def _go_escape(module: str) -> str:
    """Go module proxy case encoding: an uppercase letter becomes !lowercase."""
    return "".join(
        f"!{character.lower()}" if character.isupper() else character for character in module
    )


REGISTRY_CLIENTS: dict[str, Callable[[HttpFetcher, str], RegistryAnswer]] = {
    "cargo": crates_versions,
    "npm": npm_versions,
    "python": pypi_versions,
    "go": go_versions,
}


# --------------------------------------------------------------------------
# exception / deferral register
# --------------------------------------------------------------------------

REGISTER_PATH = pathlib.Path(".gitlab/dependency-freshness-exceptions.json")
REQUIRED_REGISTER_FIELDS = ("owner", "rationale", "recheck", "work_item")
VALID_REGISTER_ACTIONS = ("defer", "hold", "exclude")


class RegisterError(Exception):
    """The exception register is unusable."""


def load_register(repo_root: pathlib.Path, path: pathlib.Path | None = None) -> list[dict]:
    """Reviewed deferrals; every entry must carry owner/rationale/recheck/WI."""
    register_path = path or (repo_root / REGISTER_PATH)
    if not register_path.is_file():
        return []
    data = load_json(register_path)
    if not isinstance(data, dict) or not isinstance(data.get("exceptions"), list):
        raise RegisterError(f"{register_path} must contain an 'exceptions' list")
    entries: list[dict] = []
    seen: set[tuple] = set()
    for index, entry in enumerate(data["exceptions"]):
        if not isinstance(entry, dict):
            raise RegisterError(f"{register_path} exception {index} is not an object")
        entries.append(_validated_register_entry(register_path, index, entry, seen))
    return entries


def _validated_register_entry(
    register_path: pathlib.Path, index: int, entry: dict, seen: set[tuple]
) -> dict:
    for field in REQUIRED_REGISTER_FIELDS:
        value = entry.get(field)
        if not isinstance(value, str) or not value.strip():
            raise RegisterError(
                f"{register_path} exception {index} is missing a non-empty {field!r}"
            )
    action = entry.get("action", "defer")
    if action not in VALID_REGISTER_ACTIONS:
        raise RegisterError(
            f"{register_path} exception {index} action {action!r} is not one of "
            f"{VALID_REGISTER_ACTIONS}"
        )
    name = entry.get("name")
    ecosystem = entry.get("ecosystem")
    if not isinstance(name, str) or not isinstance(ecosystem, str):
        raise RegisterError(f"{register_path} exception {index} needs 'name' and 'ecosystem'")
    recheck = entry["recheck"]
    try:
        datetime.date.fromisoformat(recheck)
    except ValueError as error:
        raise RegisterError(
            f"{register_path} exception {index} recheck {recheck!r} is not an ISO date"
        ) from error
    key = (ecosystem, name, entry.get("root") or "*", entry.get("source") or "*")
    if key in seen:
        raise RegisterError(f"{register_path} exception {index} duplicates {key}")
    seen.add(key)
    normalized = dict(entry)
    normalized["action"] = action
    normalized["root"] = entry.get("root") or "*"
    normalized["source"] = entry.get("source") or "*"
    return normalized


def register_match(entry: dict, candidate: dict) -> bool:
    """Does a register entry apply to this dependency record?"""
    if entry["ecosystem"] != candidate["ecosystem"] or entry["name"] != candidate["name"]:
        return False
    if entry["root"] != "*" and entry["root"] != candidate["root"]:
        return False
    if entry["source"] != "*" and entry["source"] != candidate["source"]:
        return False
    return True


# --------------------------------------------------------------------------
# analysis
# --------------------------------------------------------------------------


@dataclasses.dataclass
class Entry:
    """One dependency of one root, with its freshness verdict."""

    root: str
    ecosystem: str
    name: str
    relationship: str
    kind: str
    source: str
    source_detail: str | None
    declarations: list[dict]
    locked: list[dict]
    registry: dict
    status: str
    notes: list[str] = dataclasses.field(default_factory=list)
    register: dict | None = None
    locked_analysis: list[dict] = dataclasses.field(default_factory=list)
    ranges: list[dict] = dataclasses.field(default_factory=list)
    patched: bool = False
    manifest_upgrade_available: bool = False

    def to_json(self) -> dict:
        return {
            "root": self.root,
            "ecosystem": self.ecosystem,
            "name": self.name,
            "relationship": self.relationship,
            "kind": self.kind,
            "source": self.source,
            "source_detail": self.source_detail,
            "declarations": self.declarations,
            "locked": self.locked,
            "locked_analysis": self.locked_analysis,
            "ranges": self.ranges,
            "manifest_upgrade_available": self.manifest_upgrade_available,
            "patched": self.patched,
            "registry": self.registry,
            "status": self.status,
            "notes": sorted(set(self.notes)),
            "register": self.register,
        }


def build_entries(root: Root) -> list[Entry]:
    """Group a root's declarations and locked packages into dependency records."""
    grouped: dict[str, dict] = {}

    def bucket(name: str) -> dict:
        return grouped.setdefault(
            name, {"declarations": [], "locked": [], "patches": root.local_patches.get(name)}
        )

    for declaration in root.declarations:
        bucket(declaration.name)["declarations"].append(declaration.to_json())
    for package in root.locked:
        bucket(package.name)["locked"].append(package.to_json())

    entries: list[Entry] = []
    for name in sorted(grouped):
        record = grouped[name]
        entries.append(_entry_for(root, name, record))
    return entries


def _entry_for(root: Root, name: str, record: dict) -> Entry:
    declarations = sorted(record["declarations"], key=lambda item: item["table"])
    locked = sorted(record["locked"], key=lambda item: (item["version"], item["lockfile"]))
    relationship = "direct" if declarations else "transitive"
    sources = {item["source"] for item in declarations} | {
        item["source_kind"] for item in locked
    }
    source = _primary_source(sources, record.get("patches"))
    detail = _source_detail(declarations, locked, record.get("patches"))
    entry = Entry(
        root=root.id,
        ecosystem=root.ecosystem,
        name=name,
        relationship=relationship,
        kind=declarations[0]["kind"] if declarations else "transitive",
        source=source,
        source_detail=detail,
        declarations=declarations,
        locked=locked,
        registry={"resolved": False, "error": None},
        status="unresolved",
    )
    if record.get("patches"):
        entry.patched = True
        entry.notes.append(f"patched by {record['patches']['declared_in']}")
        entry.notes.append(
            "an upgrade requires re-basing the local patch and refreshing its vendor tree"
        )
    if root.kind == "patch":
        entry.notes.append("local patch manifest")
    return entry


def _primary_source(sources: set[str], patch: dict | None) -> str:
    if patch is not None:
        return "path-patch"
    for candidate in ("path", "git", "registry", "workspace", "other"):
        if candidate in sources:
            return candidate
    return "registry" if not sources else sorted(sources)[0]


def _source_detail(declarations: list[dict], locked: list[dict], patch: dict | None) -> str | None:
    if patch is not None:
        document = "with LUNARWING-PATCH.md" if patch.get("patch_document") else "without a patch document"
        return f"patch path {patch.get('path')} ({document})"
    for item in declarations:
        if item.get("source_detail"):
            return item["source_detail"]
    for item in locked:
        if item.get("source_detail"):
            return item["source_detail"]
    return None


def resolve_entries(
    root: Root,
    entries: list[Entry],
    fetcher: HttpFetcher,
    register: list[dict],
    cache: dict | None = None,
) -> list[dict]:
    """Query the registry once per name and classify every entry."""
    errors: list[dict] = []
    answers: dict = cache if cache is not None else {}
    for entry in entries:
        if not _is_resolvable(root, entry):
            _classify_unresolvable(root, entry)
            continue
        key = (root.ecosystem, entry.name)
        if key not in answers:
            answers[key] = _ask_registry(root.ecosystem, entry.name, fetcher)
        answer = answers[key]
        if isinstance(answer, RegistryError):
            if answer.kind == "not-found":
                _classify_not_published(entry, answer)
                continue
            entry.registry = {"resolved": False, "error": answer.kind, "message": str(answer)}
            entry.status = "unresolved"
            entry.notes.append(f"registry error ({answer.kind}): {answer}")
            errors.append(
                {
                    "kind": answer.kind,
                    "ecosystem": root.ecosystem,
                    "name": entry.name,
                    "root": root.id,
                    "message": str(answer),
                }
            )
            continue
        _classify_resolved(root, entry, answer)
    not_published = sum(
        1 for entry in entries if entry.registry.get("error") == "not-found"
    )
    if entries and not_published * 2 > len(entries):
        errors.append(
            {
                "kind": "incomplete",
                "ecosystem": root.ecosystem,
                "name": "*",
                "root": root.id,
                "message": (
                    f"{not_published} of {len(entries)} names answered 404; a registry "
                    "that cannot resolve most of a lockfile is broken, not empty"
                ),
            }
        )
    _apply_register(entries, register, errors)
    return errors


def _is_resolvable(root: Root, entry: Entry) -> bool:
    """Only names a registry can answer for are queried.

    A `[patch]`-overridden crate keeps its registry identity and is still
    resolved (its freshness matters for re-basing the patch); a plain `path`
    dependency, a git source and a patch manifest's own dependencies are not
    published anywhere and would only produce misleading 404s.
    """
    if root.ecosystem not in REGISTRY_CLIENTS:
        return False
    if root.kind == "patch":
        return False
    if entry.patched:
        return True
    return entry.source not in {"path", "path-patch", "git", "workspace", "other"}


def _ask_registry(ecosystem: str, name: str, fetcher: HttpFetcher):
    client = REGISTRY_CLIENTS[ecosystem]
    try:
        return client(fetcher, name)
    except RegistryError as error:
        return error


def _classify_not_published(entry: Entry, error: RegistryError) -> None:
    entry.registry = {"resolved": False, "error": "not-found", "message": str(error)}
    entry.status = "not-published"
    entry.notes.append(f"the registry has no package named {entry.name!r}")
    entry.notes.append("freshness cannot be determined for this name")


def _classify_unresolvable(root: Root, entry: Entry) -> None:
    entry.registry = {"resolved": False, "error": "not-queried"}
    if root.kind == "patch":
        entry.status = "local-patch-dependency"
        entry.notes.append(
            "a patch manifest's own ranges are resolved by the consuming root's lock"
        )
        return
    if entry.declarations and not entry.locked and entry.source == "registry":
        entry.status = "unlocked-declaration"
        entry.notes.append("declared without any resolved lock entry")
        return
    if entry.source == "path-patch" or entry.source == "path":
        entry.status = "local-path"
    elif entry.source == "git":
        entry.status = "git-source"
    elif entry.source == "workspace":
        entry.status = "workspace-inherited"
    elif root.kind == "patch":
        entry.status = "local-patch-dependency"
    else:
        entry.status = "not-queried"
    if entry.status != "not-queried":
        entry.notes.append(f"no registry version list for source {entry.source!r}")


def _published_versions(answer: RegistryAnswer, ecosystem: str) -> list[Version]:
    """Stable, non-yanked versions sorted ascending."""
    parsed: list[Version] = []
    for text in answer.versions:
        if text in answer.yanked:
            continue
        version = parse_version(text, ecosystem)
        if version is not None and not version.is_prerelease:
            parsed.append(version)
    return sorted(parsed)


def _locked_version_objects(entry: Entry, ecosystem: str) -> list[tuple[Version, dict]]:
    objects: list[tuple[Version, dict]] = []
    for item in entry.locked:
        version = parse_version(item["version"], ecosystem)
        if version is not None:
            objects.append((version, item))
    return objects


def _declared_requirements(entry: Entry, ecosystem: str) -> list[Requirement]:
    """Parseable manifest ranges declared for this entry."""
    parsed: list[Requirement] = []
    for declaration in entry.declarations:
        requirement = Requirement(declaration.get("requirement"), ecosystem)
        if not requirement.parse_error:
            parsed.append(requirement)
    return parsed


def _classify_resolved(root: Root, entry: Entry, answer: RegistryAnswer) -> None:
    ecosystem = root.ecosystem
    published = _published_versions(answer, ecosystem)
    locked_objects = _locked_version_objects(entry, ecosystem)
    entry.registry = {
        "resolved": True,
        "error": None,
        "total_versions": answer.total,
        "pages": answer.pages,
        "latest_tag": answer.latest,
        "published_stable": len(published),
        "truncated": answer.truncated,
        "warnings": [dict(problem) for problem in answer.errors],
    }
    for problem in answer.errors:
        entry.notes.append(f"registry warning ({problem['kind']}): {problem['message']}")
    if answer.truncated:
        entry.status = "unresolved"
        entry.notes.append("registry answer was incomplete; verdict withheld")
        return
    if not published:
        entry.status = "unresolved"
        entry.notes.append("registry published no stable versions")
        if answer.latest:
            entry.notes.append(f"the registry's newest answer is {answer.latest}")
        return
    requirements = _declared_requirements(entry, ecosystem)
    entry.locked_analysis = [
        _analyze_locked(ecosystem, version, item, published, answer, requirements)
        for version, item in locked_objects
    ]
    entry.ranges = _range_verdict(entry, ecosystem, published)
    entry.manifest_upgrade_available = any(
        verdict["parsed"] and verdict["admits_latest_available"] is False
        for verdict in entry.ranges
    )
    if entry.manifest_upgrade_available:
        entry.notes.append(
            "the declared range excludes the newest published release; "
            "reaching it needs a manifest change, not a lockfile update"
        )
    if entry.relationship == "transitive":
        entry.notes.append(
            "transitive: the resolver picks this version inside its dependents' "
            "ranges, so a newer upstream release is not automatically available"
        )
    entry.status = _entry_status(entry)


def _analyze_locked(
    ecosystem: str,
    locked: Version,
    item: dict,
    published: list[Version],
    answer: RegistryAnswer,
    requirements: list[Requirement],
) -> dict:
    """Compare one locked version with everything the registry publishes.

    A newer release counts as a *lockfile* update only when it stays inside
    the locked version's compatibility track **and** a declared manifest range
    admits it; anything else needs a manifest change first, so it is reported
    as a breaking/manifest-range upgrade instead.
    """
    newer = [version for version in published if version > locked]
    lockfile_updates = [
        version
        for version in newer
        if semver_compatible(locked, version) and _admits_any(requirements, version)
    ]
    manifest_upgrades = [version for version in newer if version not in lockfile_updates]
    in_range = None if not requirements else _admits_any(requirements, locked)
    analysis = {
        "version": item["version"],
        "lockfile": item["lockfile"],
        "source": item["source"],
        "source_kind": item["source_kind"],
        "yanked": item["version"] in answer.yanked,
        "in_declared_range": in_range,
        "duplicate": in_range is False,
        "latest_compatible": lockfile_updates[-1].raw if lockfile_updates else None,
        "latest_breaking": manifest_upgrades[-1].raw if manifest_upgrades else None,
        "latest_available": newer[-1].raw if newer else None,
        "compatible_update": bool(lockfile_updates),
        "breaking_upgrade": bool(manifest_upgrades),
    }
    if analysis["yanked"]:
        analysis["note"] = "locked version is yanked upstream"
    if analysis["duplicate"]:
        analysis["note"] = (
            "no declared range admits this locked version; it is pinned by a "
            "dependent, so its upgrade is that dependent's decision"
        )
    return analysis


def _admits_any(requirements: list[Requirement], version: Version) -> bool:
    if not requirements:
        return True
    return any(requirement.matches(version) is True for requirement in requirements)


def _primary_analysis(entry: Entry) -> list[dict]:
    """Locked versions that carry the entry's verdict.

    A version no declared range admits is a duplicate pinned by a dependent
    (`axum 0.6.20` beside the declared `0.8.9`); it is reported, but it must
    not make a current direct dependency look stale.
    """
    primary = [
        analysis
        for analysis in entry.locked_analysis
        if analysis.get("in_declared_range") is not False
    ]
    return primary or entry.locked_analysis


def _entry_status(entry: Entry) -> str:
    if not entry.locked_analysis:
        return "unlocked-declaration" if entry.declarations else "current"
    primary = _primary_analysis(entry)
    if any(analysis["compatible_update"] for analysis in primary):
        return "compatible-update"
    if any(analysis["breaking_upgrade"] for analysis in primary):
        return "breaking-upgrade"
    return "current"


def _range_verdict(entry: Entry, ecosystem: str, published: list[Version]) -> list[dict]:
    """Whether each declared manifest range still admits the newest versions."""
    verdicts: list[dict] = []
    locked = _locked_version_objects(entry, ecosystem)
    base = max((version for version, _item in locked), default=None)
    compatible = (
        [version for version in published if version > base and semver_compatible(base, version)]
        if base is not None
        else []
    )
    for declaration in entry.declarations:
        requirement = declaration.get("requirement")
        parsed = Requirement(requirement, ecosystem)
        verdict = {
            "manifest": declaration["manifest"],
            "table": declaration["table"],
            "requirement": requirement,
            "parsed": not parsed.parse_error,
            "error": parsed.parse_error,
            "latest_in_range": None,
            "latest_available": published[-1].raw if published else None,
            "admits_latest_compatible": None,
            "admits_latest_available": None,
        }
        if parsed.parse_error or not published:
            verdicts.append(verdict)
            continue
        in_range = [version for version in published if parsed.matches(version)]
        verdict["latest_in_range"] = in_range[-1].raw if in_range else None
        verdict["admits_latest_available"] = bool(
            in_range and in_range[-1] == published[-1]
        )
        if base is not None:
            verdict["admits_latest_compatible"] = (
                parsed.matches(compatible[-1]) if compatible else True
            )
        verdicts.append(verdict)
    return verdicts


def _apply_register(entries: list[Entry], register: list[dict], errors: list[dict]) -> None:
    for entry in entries:
        candidate = {
            "ecosystem": entry.ecosystem,
            "name": entry.name,
            "root": entry.root,
            "source": entry.source,
        }
        for rule in register:
            if not register_match(rule, candidate):
                continue
            entry.register = {
                "action": rule["action"],
                "owner": rule["owner"],
                "rationale": rule["rationale"],
                "recheck": rule["recheck"],
                "work_item": rule["work_item"],
            }
            if rule["action"] in {"defer", "hold"} and entry.status in {
                "compatible-update",
                "breaking-upgrade",
            }:
                entry.notes.append(
                    f"{rule['action']} by {rule['owner']} until {rule['recheck']} "
                    f"({rule['work_item']})"
                )
                entry.status = "deferred" if rule["action"] == "defer" else "held"
            elif rule["action"] == "exclude":
                entry.notes.append(f"excluded by {rule['owner']} ({rule['work_item']})")
                entry.status = "excluded"
            break


# --------------------------------------------------------------------------
# report assembly
# --------------------------------------------------------------------------


def source_revision(repo_root: pathlib.Path) -> dict:
    """Commit, branch and dirty state of the scanned tree."""
    revision = {
        "commit": None,
        "short_commit": None,
        "branch": None,
        "dirty": None,
        "describe": None,
    }
    try:
        head = subprocess.run(
            ["git", "rev-parse", "HEAD"],
            cwd=repo_root,
            capture_output=True,
            text=True,
            check=False,
        )
        if head.returncode == 0:
            revision["commit"] = head.stdout.strip()
            revision["short_commit"] = revision["commit"][:12]
        branch = subprocess.run(
            ["git", "rev-parse", "--abbrev-ref", "HEAD"],
            cwd=repo_root,
            capture_output=True,
            text=True,
            check=False,
        )
        if branch.returncode == 0:
            revision["branch"] = branch.stdout.strip()
        status = subprocess.run(
            ["git", "status", "--porcelain"],
            cwd=repo_root,
            capture_output=True,
            text=True,
            check=False,
        )
        if status.returncode == 0:
            revision["dirty"] = bool(status.stdout.strip())
        describe = subprocess.run(
            ["git", "describe", "--tags", "--always"],
            cwd=repo_root,
            capture_output=True,
            text=True,
            check=False,
        )
        if describe.returncode == 0:
            revision["describe"] = describe.stdout.strip()
    except FileNotFoundError:
        revision["error"] = "git binary unavailable"
    return revision


@dataclasses.dataclass
class ReportInput:
    """The assembled scan result a report is rendered from."""

    roots: list[Root]
    entries: list[Entry]
    errors: list[dict]
    gaps: list[dict]
    register: list[dict]
    scanned_at: str
    revision: dict
    max_age_days: int
    offline: bool = False
    tracked: Sequence[str] | None = None


def build_report(data: ReportInput) -> dict:
    roots = data.roots
    entries = data.entries
    errors = data.errors
    gaps = data.gaps
    register = data.register
    scanned_at = data.scanned_at
    revision = data.revision
    max_age_days = data.max_age_days
    offline = data.offline
    tracked = data.tracked
    counts: dict[str, int] = {}
    for entry in entries:
        counts[entry.status] = counts.get(entry.status, 0) + 1
    ungrouped = ungrouped_package_files(roots, gaps, tracked)
    truncated = incomplete_answers(entries)
    degraded = degraded_sources(entries)
    # An offline run resolves nothing, so it can never claim completeness: a
    # reader must not mistake "no registry was asked" for "nothing is stale".
    # The same holds for a scan that produced no dependency at all, or that
    # left a tracked package file unaccounted for.
    complete = (
        bool(entries)
        and not errors
        and not truncated
        and offline is False
        and not ungrouped
    )
    summary = {
        "roots": len(roots),
        "entries": len(entries),
        "direct": sum(1 for entry in entries if entry.relationship == "direct"),
        "transitive": sum(1 for entry in entries if entry.relationship == "transitive"),
        "compatible_updates": sum(
            1
            for entry in entries
            if any(item["compatible_update"] for item in _primary_analysis(entry))
        ),
        "breaking_upgrades": sum(
            1
            for entry in entries
            if any(item["breaking_upgrade"] for item in _primary_analysis(entry))
        ),
        "duplicate_lock_versions": sum(
            1 for entry in entries for item in entry.locked_analysis if item.get("duplicate")
        ),
        "outdated_duplicate_versions": sum(
            1
            for entry in entries
            for item in entry.locked_analysis
            if item.get("duplicate")
            and (item["compatible_update"] or item["breaking_upgrade"])
        ),
        "manifest_range_upgrades": sum(
            1 for entry in entries if entry.manifest_upgrade_available
        ),
        "local_patched": sum(1 for entry in entries if entry.patched),
        "current": counts.get("current", 0),
        "deferred": counts.get("deferred", 0),
        "held": counts.get("held", 0),
        "unlocked_declarations": counts.get("unlocked-declaration", 0),
        "unresolved": sum(
            count for status, count in counts.items() if status in UNRESOLVED_STATUSES
        ),
        "registry_errors": len(errors),
        "incomplete_answers": len(truncated),
        "degraded_sources": len(degraded),
        "coverage_gaps": len(gaps),
        "ungrouped_files": len(ungrouped),
        "status_counts": dict(sorted(counts.items())),
    }
    return {
        "schema": SCHEMA,
        "tool": TOOL,
        "generated_by": "run this script; see .gitlab/scripts/dependency-freshness.py",
        "scanned_at": scanned_at,
        "source_revision": revision,
        "max_age_days": max_age_days,
        "offline": offline,
        "complete": complete,
        "summary": summary,
        "deferred_coverage": list(DEFERRED_COVERAGE),
        "coverage_gaps": gaps,
        "ungrouped_files": ungrouped,
        "registry_errors": errors,
        "incomplete_answers": truncated,
        "degraded_sources": degraded,
        "register": {
            "path": str(REGISTER_PATH),
            "entries": len(register),
            "overdue": overdue_register_entries(register, scanned_at),
        },
        "roots": [root.to_json() for root in roots],
        "entries": [entry.to_json() for entry in entries],
    }


UNRESOLVED_STATUSES = frozenset(
    {
        "unresolved",
        "unlocked-declaration",
        "not-queried",
        "not-published",
        "local-path",
        "git-source",
        "workspace-inherited",
        "local-patch-dependency",
    }
)


def _registry_warnings(entry: Entry, kind: str) -> list[dict]:
    warnings = entry.registry.get("warnings")
    if not isinstance(warnings, list):
        return []
    return [item for item in warnings if isinstance(item, dict) and item.get("kind") == kind]


def incomplete_answers(entries: list[Entry]) -> list[dict]:
    """Entries whose registry answer was truncated; their verdict is withheld."""
    answers: list[dict] = []
    for entry in entries:
        if not entry.registry.get("truncated"):
            continue
        warnings = _registry_warnings(entry, "incomplete")
        message = warnings[0]["message"] if warnings else "registry answer was incomplete"
        answers.append(
            {
                "ecosystem": entry.ecosystem,
                "name": entry.name,
                "root": entry.root,
                "message": message,
            }
        )
    return answers


def degraded_sources(entries: list[Entry]) -> list[dict]:
    """Entries answered through a fallback source; informational, not a failure."""
    degraded: list[dict] = []
    for entry in entries:
        for warning in _registry_warnings(entry, "degraded"):
            degraded.append(
                {
                    "ecosystem": entry.ecosystem,
                    "name": entry.name,
                    "root": entry.root,
                    "message": warning.get("message", ""),
                }
            )
    return degraded


def ungrouped_package_files(
    roots: list[Root], gaps: list[dict], tracked: Sequence[str] | None
) -> list[str]:
    """Tracked package files that belong to no root and are not a known gap."""
    if tracked is None:
        return []
    grouped: set[str] = set()
    for root in roots:
        grouped.update(root.grouped_files)
        grouped.update(root.manifests)
        grouped.update(root.lockfiles)
    grouped.update(gap["path"] for gap in gaps)
    missing: list[str] = []
    for path in tracked:
        if is_excluded(path):
            continue
        if classify(path) is None:
            continue
        if path not in grouped:
            missing.append(path)
    return sorted(missing)


def overdue_register_entries(register: list[dict], scanned_at: str) -> list[dict]:
    """Register entries whose re-check date has passed."""
    try:
        today = datetime.date.fromisoformat(scanned_at[:10])
    except ValueError:
        return []
    overdue: list[dict] = []
    for entry in register:
        try:
            recheck = datetime.date.fromisoformat(entry["recheck"])
        except ValueError:
            continue
        if recheck < today:
            overdue.append(
                {
                    "name": entry["name"],
                    "ecosystem": entry["ecosystem"],
                    "root": entry["root"],
                    "owner": entry["owner"],
                    "recheck": entry["recheck"],
                    "work_item": entry["work_item"],
                }
            )
    return overdue


def render_summary(report: dict) -> str:
    """Compact human-readable view of a report."""
    summary = report["summary"]
    revision = report["source_revision"]
    lines = [
        f"{TOOL} schema {report['schema']}",
        f"scanned_at: {report['scanned_at']}",
        f"source: {revision.get('short_commit') or 'unknown'} "
        f"(branch {revision.get('branch') or 'unknown'}, dirty={revision.get('dirty')})",
        f"roots: {summary['roots']}  entries: {summary['entries']} "
        f"(direct {summary['direct']}, transitive {summary['transitive']})",
        f"compatible lockfile updates: {summary['compatible_updates']}  "
        f"breaking upgrades: {summary['breaking_upgrades']}  "
        f"duplicate lock versions: {summary['duplicate_lock_versions']} "
        f"({summary['outdated_duplicate_versions']} outdated)  "
        f"manifest-range upgrades: {summary['manifest_range_upgrades']}  "
        f"current: {summary['current']}  local patches: {summary['local_patched']}",
        f"deferred: {summary['deferred']}  held: {summary['held']}  "
        f"unlocked declarations: {summary['unlocked_declarations']}  "
        f"unresolved: {summary['unresolved']}",
        f"registry errors: {summary['registry_errors']}  "
        f"coverage gaps: {summary['coverage_gaps']}  "
        f"complete: {report['complete']}"
        + ("  (offline run: no registry was queried)" if report.get("offline") else ""),
    ]
    lines.extend(_summary_update_lines(report))
    lines.extend(_summary_problem_lines(report))
    lines.extend(_summary_register_lines(report))
    lines.extend(_summary_coverage_lines(report))
    return "\n".join(lines) + "\n"


def _summary_update_lines(report: dict) -> list[str]:
    lines: list[str] = []
    for entry in report["entries"]:
        for analysis in entry["locked_analysis"]:
            if not (analysis["compatible_update"] or analysis["breaking_upgrade"]):
                continue
            lines.append(
                f"  [{entry['status']}] {entry['ecosystem']}:{entry['name']} "
                f"root={entry['root']} {entry['relationship']}"
                f"{' patched' if entry['patched'] else ''} "
                f"locked={analysis['version']} "
                f"compatible={analysis['latest_compatible'] or '-'} "
                f"breaking={analysis['latest_breaking'] or '-'} "
                f"range={'needs-manifest-change' if entry['manifest_upgrade_available'] else 'ok'}"
            )
    return lines


def _summary_problem_lines(report: dict) -> list[str]:
    lines: list[str] = []
    for problem in report["registry_errors"]:
        lines.append(
            f"  [registry-error] {problem['ecosystem']}:{problem['name']} "
            f"root={problem['root']} {problem['kind']}: {problem['message']}"
        )
    for problem in report["incomplete_answers"]:
        lines.append(
            f"  [incomplete] {problem['ecosystem']}:{problem['name']} "
            f"root={problem['root']}: {problem['message']}"
        )
    for problem in report.get("degraded_sources", []):
        lines.append(
            f"  [degraded] {problem['ecosystem']}:{problem['name']} "
            f"root={problem['root']}: {problem['message']}"
        )
    for entry in report["entries"]:
        if entry["status"] != "unlocked-declaration":
            continue
        for declaration in entry["declarations"]:
            lines.append(
                f"  [unlocked] {entry['ecosystem']}:{entry['name']} "
                f"root={entry['root']} {declaration['table']} "
                f"requires {declaration['requirement']}"
            )
    return lines


def _summary_register_lines(report: dict) -> list[str]:
    register = report["register"]
    lines = [f"register: {register['path']} ({register['entries']} entries)"]
    for entry in register["overdue"]:
        lines.append(
            f"  [overdue] {entry['ecosystem']}:{entry['name']} root={entry['root']} "
            f"owner={entry['owner']} recheck={entry['recheck']} ({entry['work_item']})"
        )
    return lines


def _summary_coverage_lines(report: dict) -> list[str]:
    lines = ["deferred coverage:"]
    for item in report["deferred_coverage"]:
        lines.append(f"  - {item['scope']}: {item['reason']}")
    for gap in report["coverage_gaps"]:
        lines.append(f"  - unparsed lockfile {gap['path']}: {gap['reason']}")
    for path in report.get("ungrouped_files", []):
        lines.append(f"  - tracked package file in no root: {path}")
    return lines


def render_baseline(report: dict) -> str:
    """Markdown baseline: aggregate counts plus the actionable rows."""
    summary = report["summary"]
    revision = report["source_revision"]
    lines = [
        "# Dependency freshness baseline",
        "",
        "Generated by `.gitlab/scripts/dependency-freshness.py`; do not edit by hand.",
        "",
        f"- scan: `{report['scanned_at']}`",
        f"- source: `{revision.get('commit') or 'unknown'}` (branch "
        f"`{revision.get('branch') or 'unknown'}`)",
        f"- complete: `{report['complete']}`"
        + ("" if not report.get("offline") else " (offline: no registry queried)"),
        f"- roots: {summary['roots']}, dependencies: {summary['entries']} "
        f"(direct {summary['direct']}, transitive {summary['transitive']})",
        "",
        "| Verdict | Count |",
        "| --- | --- |",
    ]
    for status, count in summary["status_counts"].items():
        lines.append(f"| `{status}` | {count} |")
    lines.extend(["", "## Compatible lockfile updates", "", _baseline_table(report, "compatible_update")])
    lines.extend(["", "## Breaking / manifest-range upgrades", "", _baseline_table(report, "breaking_upgrade")])
    lines.extend(["", "## Deferred, held and excluded", "", _baseline_register_table(report)])
    lines.extend(["", "## Problems", ""])
    problems = report["registry_errors"] + report["incomplete_answers"]
    if not problems:
        lines.append("No registry error and no incomplete answer.")
    for problem in problems:
        lines.append(
            f"- `{problem['ecosystem']}:{problem['name']}` in `{problem['root']}`: "
            f"{problem.get('kind', 'incomplete')} — {problem['message']}"
        )
    for problem in report.get("degraded_sources", []):
        lines.append(
            f"- degraded source for `{problem['ecosystem']}:{problem['name']}` in "
            f"`{problem['root']}`: {problem['message']}"
        )
    lines.extend(["", "## Unlocked declarations", ""])
    unlocked = [
        (entry, declaration)
        for entry in report["entries"]
        if entry["status"] == "unlocked-declaration"
        for declaration in entry["declarations"]
    ]
    if not unlocked:
        lines.append("None.")
    for entry, declaration in unlocked:
        lines.append(
            f"- `{entry['ecosystem']}:{entry['name']}` in `{entry['root']}` "
            f"(`{declaration['table']}` requires `{declaration['requirement']}`)"
        )
    lines.extend(["", "## Coverage this scan does not claim", ""])
    for item in report["deferred_coverage"]:
        lines.append(f"- {item['scope']}: {item['reason']}")
    for gap in report["coverage_gaps"]:
        lines.append(f"- unparsed lockfile `{gap['path']}`: {gap['reason']}")
    for path in report.get("ungrouped_files", []):
        lines.append(f"- tracked package file in no root: `{path}`")
    return "\n".join(lines) + "\n"


def _baseline_table(report: dict, flag: str) -> str:
    """Rows whose locked-version analysis carries `flag`.

    An entry with both a compatible update and a breaking upgrade appears in
    both tables: the two are different actions, not one verdict.
    """
    header = (
        "| Root | Package | Kind | Locked | Compatible | Breaking | Range | Patched | Note |\n"
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- |"
    )
    rows: list[str] = []
    for entry in report["entries"]:
        for analysis in entry["locked_analysis"]:
            if not analysis[flag]:
                continue
            note = "duplicate pin" if analysis.get("duplicate") else ""
            if analysis.get("yanked"):
                note = f"{note}; yanked".strip("; ")
            rows.append(
                f"| `{entry['root']}` | `{entry['name']}` | {entry['relationship']} "
                f"| {analysis['version']} | {analysis['latest_compatible'] or '-'} "
                f"| {analysis['latest_breaking'] or '-'} "
                f"| {'manifest change' if entry['manifest_upgrade_available'] else 'ok'} "
                f"| {'yes' if entry['patched'] else 'no'} | {note} |"
            )
    return header if not rows else header + "\n" + "\n".join(rows)


def _baseline_register_table(report: dict) -> str:
    rows = [
        entry for entry in report["entries"] if entry["register"] is not None
    ]
    if not rows:
        return "No dependency is currently deferred, held or excluded."
    lines = [
        "| Root | Package | Action | Owner | Re-check | Work item | Rationale |",
        "| --- | --- | --- | --- | --- | --- | --- |",
    ]
    for entry in rows:
        register = entry["register"]
        lines.append(
            f"| `{entry['root']}` | `{entry['name']}` | {register['action']} "
            f"| {register['owner']} | {register['recheck']} | {register['work_item']} "
            f"| {register['rationale'].replace('|', '/')} |"
        )
    return "\n".join(lines)


# --------------------------------------------------------------------------
# command line
# --------------------------------------------------------------------------


def utc_now() -> str:
    return datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0).isoformat()


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="dependency-freshness",
        description=(
            "Inventory dependency freshness across every tracked first-party "
            "package root. Reads only; mutates nothing."
        ),
    )
    parser.add_argument("--repo-root", type=pathlib.Path, default=pathlib.Path("."))
    parser.add_argument(
        "--json-out",
        type=pathlib.Path,
        default=pathlib.Path("dependency-freshness.json"),
        help="machine-readable report path",
    )
    parser.add_argument(
        "--summary-out",
        type=pathlib.Path,
        default=pathlib.Path("dependency-freshness.txt"),
        help="human-readable summary path",
    )
    parser.add_argument("--ecosystem", action="append", dest="ecosystems")
    parser.add_argument("--root", action="append", dest="roots")
    parser.add_argument("--register", type=pathlib.Path, default=None)
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT)
    parser.add_argument("--retries", type=int, default=DEFAULT_RETRIES)
    parser.add_argument("--max-rps", type=float, default=DEFAULT_MAX_RPS)
    parser.add_argument("--max-age-days", type=int, default=DEFAULT_MAX_AGE_DAYS)
    parser.add_argument(
        "--offline",
        action="store_true",
        help="discover roots and classify declarations without any registry query",
    )
    parser.add_argument(
        "--check-age",
        type=pathlib.Path,
        default=None,
        help="fail when an existing report's scanned_at is older than --max-age-days",
    )
    parser.add_argument(
        "--baseline-out",
        type=pathlib.Path,
        default=None,
        help="optional Markdown baseline path",
    )
    parser.add_argument("--stdout", action="store_true", help="print the summary to stdout")
    return parser.parse_args(argv)


@dataclasses.dataclass
class ScanOptions:
    """Everything one scan needs beyond the repository and the fetcher."""

    register: list[dict] = dataclasses.field(default_factory=list)
    scanned_at: str = ""
    ecosystems: Sequence[str] | None = None
    roots: Sequence[str] | None = None
    max_age_days: int = DEFAULT_MAX_AGE_DAYS
    files: Iterable[str] | None = None


def scan(
    repo_root: pathlib.Path,
    fetcher: HttpFetcher | None,
    options: ScanOptions,
) -> dict:
    """Discover, resolve and classify every root; returns the report."""
    roots, gaps = discover_roots(repo_root, files=options.files)
    tracked = tracked_files(repo_root, options.files)
    discovered = len(roots)
    filtered = bool(options.ecosystems or options.roots)
    roots = _filter_roots(roots, options.ecosystems, options.roots)
    if not roots:
        raise ScannerError(
            f"no package root selected: discovery found {discovered} tracked root(s) "
            f"and the --ecosystem/--root filters matched none of them; an empty "
            "selection is a discovery failure, never an empty inventory"
        )
    entries: list[Entry] = []
    errors: list[dict] = []
    cache: dict = {}
    for root in roots:
        root_entries = build_entries(root)
        entries.extend(root_entries)
        if fetcher is None:
            for entry in root_entries:
                _classify_unresolvable(root, entry)
        else:
            errors.extend(
                resolve_entries(root, root_entries, fetcher, options.register, cache)
            )
    if fetcher is None:
        _apply_register(entries, options.register, errors)
    report = ReportInput(
        roots=roots,
        entries=entries,
        errors=errors,
        gaps=gaps,
        register=options.register,
        scanned_at=options.scanned_at,
        revision=source_revision(repo_root),
        max_age_days=options.max_age_days,
        offline=fetcher is None,
        tracked=[] if filtered else tracked,
    )
    return build_report(report)


def _filter_roots(
    roots: list[Root], ecosystems: Sequence[str] | None, root_filters: Sequence[str] | None
) -> list[Root]:
    selected = roots
    if ecosystems:
        wanted = set(ecosystems)
        selected = [root for root in selected if root.ecosystem in wanted]
    if root_filters:
        wanted = set(root_filters)
        selected = [root for root in selected if root.id in wanted]
    return selected


def check_report_age(path: pathlib.Path, max_age_days: int, now: str | None = None) -> int:
    """EXIT_OK when fresh, EXIT_STALE when old, EXIT_INCOMPLETE when unreadable."""
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        print(f"ERROR: cannot read report {path}: {error}", file=sys.stderr)
        return EXIT_INCOMPLETE
    scanned_at = data.get("scanned_at") if isinstance(data, dict) else None
    if not isinstance(scanned_at, str):
        print(f"ERROR: report {path} has no scanned_at", file=sys.stderr)
        return EXIT_INCOMPLETE
    try:
        moment = datetime.datetime.fromisoformat(scanned_at)
    except ValueError:
        print(f"ERROR: report {path} has an unparseable scanned_at {scanned_at!r}", file=sys.stderr)
        return EXIT_INCOMPLETE
    reference = datetime.datetime.fromisoformat(now) if now else datetime.datetime.now(
        datetime.timezone.utc
    )
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=datetime.timezone.utc)
    if reference.tzinfo is None:
        reference = reference.replace(tzinfo=datetime.timezone.utc)
    age_days = (reference - moment).total_seconds() / 86400
    if age_days > max_age_days:
        print(
            f"ERROR: {path} was scanned {age_days:.1f} days ago (limit {max_age_days})",
            file=sys.stderr,
        )
        return EXIT_STALE
    print(f"Report {path} is {age_days:.1f} days old (limit {max_age_days}).")
    return EXIT_OK


def write_outputs(
    report: dict,
    json_out: pathlib.Path,
    summary_out: pathlib.Path,
    baseline_out: pathlib.Path | None = None,
) -> None:
    json_out.parent.mkdir(parents=True, exist_ok=True)
    summary_out.parent.mkdir(parents=True, exist_ok=True)
    json_out.write_text(
        json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    summary_out.write_text(render_summary(report), encoding="utf-8")
    if baseline_out is not None:
        baseline_out.parent.mkdir(parents=True, exist_ok=True)
        baseline_out.write_text(render_baseline(report), encoding="utf-8")


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    repo_root = args.repo_root.resolve()
    if args.check_age is not None:
        return check_report_age(args.check_age, args.max_age_days)
    try:
        register = load_register(repo_root, args.register)
    except (RegisterError, ScannerError) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return EXIT_USAGE
    fetcher = (
        None
        if args.offline
        else HttpFetcher(
            FetcherTuning(timeout=args.timeout, retries=args.retries, max_rps=args.max_rps)
        )
    )
    options = ScanOptions(
        register=register,
        scanned_at=utc_now(),
        ecosystems=args.ecosystems,
        roots=args.roots,
        max_age_days=args.max_age_days,
    )
    try:
        report = scan(repo_root, fetcher, options)
    except ScannerError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return EXIT_INCOMPLETE
    write_outputs(report, args.json_out, args.summary_out, args.baseline_out)
    summary = render_summary(report)
    if args.stdout:
        print(summary, end="")
    else:
        print(summary.splitlines()[0])
        print(f"wrote {args.json_out} and {args.summary_out}")
    if report.get("offline"):
        print(
            "ERROR: --offline resolved no registry versions; the report is a "
            "discovery listing, not a freshness inventory",
            file=sys.stderr,
        )
        return EXIT_INCOMPLETE
    if not report["complete"]:
        print(
            "ERROR: the inventory is incomplete; a registry error or truncated "
            "answer must never be read as 'everything is current'",
            file=sys.stderr,
        )
        return EXIT_INCOMPLETE
    if report["register"]["overdue"]:
        print("ERROR: overdue dependency deferrals in the exception register", file=sys.stderr)
        return EXIT_STALE
    return EXIT_OK


if __name__ == "__main__":
    raise SystemExit(main())
