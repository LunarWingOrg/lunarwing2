"""Install mapped skills into a tenant's ``skills/`` directory.

The mapper produces owner-agnostic ``MappedSkill`` rows; this module is the
write path the adapter's scope list still called outstanding. It writes
``<skills_dir>/<name>/SKILL.md`` plus every sidecar, which is exactly the layout
LunarWing's single-level discovery reads (``ic/src/skills/registry.rs``).

Three properties matter and are enforced here rather than assumed:

* **No duplicate destinations.** Flattening drops the Hermes category level, so
  two sources can map onto one ``skills/<name>/``. Writing both would leave a
  directory whose contents are whichever skill happened to be written last, so
  the collision is resolved (or rejected) *before* anything is written.
* **No partial installs.** A skill is staged in a sibling temp directory and
  moved into place, so a failure never leaves a half-written skill that
  discovery would load.
* **Fidelity is measured, not assumed.** :func:`verify_selection` re-reads the
  installed file and scores it with a Python port of LunarWing's own
  ``score_skill`` (``ic/src/skills/selector.rs``), comparing the installed
  result against the source. The adapter reports a mismatch instead of claiming
  a faithful import.

The module never writes outside *skills_dir* and never follows a symlink out of
it: a tenant-owned directory is untrusted input at import time.
"""

from __future__ import annotations

import os
import re
import shutil
import tempfile
from dataclasses import dataclass, field
from pathlib import Path

from hermes_kawarimi.model import MappedSkill

# Mirrors ic/src/skills/selector.rs
MAX_KEYWORD_SCORE = 30
MAX_TAG_SCORE = 15
MAX_REGEX_SCORE = 40
KEYWORD_EXACT_SCORE = 10
KEYWORD_SUBSTRING_SCORE = 5
TAG_SCORE = 3
PATTERN_SCORE = 20

# Mirrors ic/src/skills/registry.rs — a SKILL.md above this is rejected outright.
MAX_PROMPT_FILE_SIZE = 64 * 1024

# Mirrors ic/src/skills/mod.rs
_SKILL_NAME_RE = re.compile(r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$")

# Words are compared after stripping non-alphanumerics (selector.rs word match).
_NON_ALNUM = re.compile(r"[^0-9A-Za-z]")


class SkillInstallError(Exception):
    """Raised when the destination tree is unusable before any write happens."""


@dataclass
class InstalledSkill:
    """One skill as it landed on disk, with what the installer had to say."""

    name: str
    source_rel: str
    path: str
    files_written: int = 0
    bytes_written: int = 0
    warnings: list[str] = field(default_factory=list)


@dataclass
class InstallReport:
    installed: list[InstalledSkill] = field(default_factory=list)
    rejected: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)

    @property
    def ok(self) -> bool:
        return not self.rejected


# --------------------------------------------------------------------------- #
# Destination resolution
# --------------------------------------------------------------------------- #


def resolve_destinations(skills: list[MappedSkill]) -> tuple[list[MappedSkill], list[str]]:
    """Split skills into (installable, rejection notes).

    A destination is rejected when two sources flatten onto the same
    ``skills/<name>/`` — writing both is silent data loss, so neither is written
    and both source paths are named in the rejection. An unusable name (one the
    mapper could not slugify) is rejected the same way.
    """
    by_name: dict[str, list[MappedSkill]] = {}
    rejected: list[str] = []

    for skill in skills:
        if not _SKILL_NAME_RE.match(skill.name):
            rejected.append(
                f"{skill.source_rel}: unusable destination name '{skill.name}' — not installed"
            )
            continue
        by_name.setdefault(skill.name, []).append(skill)

    installable: list[MappedSkill] = []
    for name in sorted(by_name):
        group = by_name[name]
        if len(group) == 1:
            installable.append(group[0])
            continue
        sources = ", ".join(sorted(s.source_rel for s in group))
        rejected.append(
            f"destination collision on skills/{name}/: {sources} — "
            f"none installed; rename one source skill or drop it from the import"
        )
    return installable, rejected


# --------------------------------------------------------------------------- #
# Writing
# --------------------------------------------------------------------------- #


def install_skills(
    skills: list[MappedSkill], skills_dir: Path, owner: str | None = None
) -> InstallReport:
    """Write every installable skill under *skills_dir*.

    Idempotent: an existing ``skills/<name>/`` is replaced wholesale, so a
    repeat import converges on the mapped content instead of merging with
    whatever a previous import left behind.

    *owner* names the tenant account. The import runs as root, but the daemon
    that reads these files does not, so the tree is handed to the tenant
    account when it exists; a missing account is a warning, not a failure.
    """
    report = InstallReport()
    installable, rejected = resolve_destinations(skills)
    report.rejected.extend(rejected)

    try:
        skills_dir.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        raise SkillInstallError(f"cannot create skills dir {skills_dir}: {exc}") from exc
    if skills_dir.is_symlink():
        raise SkillInstallError(f"skills dir {skills_dir} is a symlink — refusing to write")

    uid, gid = _owner_ids(owner)
    if owner and uid is None:
        report.warnings.append(
            f"no local account '{owner}' — installed skills stay root-owned; "
            f"the tenant daemon may not be able to read them"
        )

    for skill in installable:
        try:
            installed = _install_one(skill, skills_dir, uid, gid)
        except OSError as exc:
            report.rejected.append(f"{skill.source_rel}: write failed: {exc}")
            continue
        report.installed.append(installed)
        report.warnings.extend(f"{skill.name}: {w}" for w in installed.warnings)

    return report


def _owner_ids(owner: str | None) -> tuple[int | None, int | None]:
    if not owner:
        return None, None
    try:
        import pwd

        entry = pwd.getpwnam(owner)
    except (ImportError, KeyError):
        return None, None
    return entry.pw_uid, entry.pw_gid


def _install_one(
    skill: MappedSkill, skills_dir: Path, uid: int | None, gid: int | None
) -> InstalledSkill:
    dest = skills_dir / skill.name
    if dest.is_symlink():
        raise OSError(f"{dest} is a symlink — refusing to replace it")

    staged = Path(tempfile.mkdtemp(prefix=f".{skill.name}.", dir=str(skills_dir)))
    try:
        _write_tree(staged, skill)
        # mkdtemp is 0700 and the files are root's: the daemon runs as the
        # tenant account and could not read either. Widen before publishing.
        ownership_note = _normalize_modes(staged, uid, gid)
        if dest.exists():
            shutil.rmtree(dest)
        os.replace(staged, dest)
    except BaseException:
        shutil.rmtree(staged, ignore_errors=True)
        raise

    written = _tree_stats(dest)
    warnings: list[str] = []
    if ownership_note:
        warnings.append(ownership_note)
    size = len(skill.skill_md.encode("utf-8"))
    if size > MAX_PROMPT_FILE_SIZE:
        warnings.append(
            f"SKILL.md is {size} bytes (> {MAX_PROMPT_FILE_SIZE}); "
            f"LunarWing rejects it at discovery"
        )
    return InstalledSkill(
        name=skill.name,
        source_rel=skill.source_rel,
        path=str(dest),
        files_written=written[0],
        bytes_written=written[1],
        warnings=warnings,
    )


def _normalize_modes(root: Path, uid: int | None, gid: int | None) -> str | None:
    """Make the staged tree readable by the tenant daemon, not just by root.

    Returns a note when ownership could not be transferred. A non-root import
    (a dry run into a scratch dir, a rehearsal) cannot give files away, and the
    modes above already made the tree readable, so that is a warning rather than
    a failed install.
    """
    note: str | None = None
    for path in [root, *root.rglob("*")]:
        os.chmod(path, 0o755 if path.is_dir() else 0o644)
        if uid is None or gid is None:
            continue
        try:
            os.chown(path, uid, gid)
        except OSError as exc:
            note = f"could not hand {path} to uid {uid}: {exc}"
    return note


def _write_tree(root: Path, skill: MappedSkill) -> None:
    """Materialize SKILL.md + sidecars under *root*, rejecting path escapes."""
    files = {"SKILL.md": skill.skill_md, **skill.sidecars}
    for rel_path, content in files.items():
        target = _safe_join(root, rel_path)
        target.parent.mkdir(parents=True, exist_ok=True)
        with open(target, "w", encoding="utf-8") as handle:
            handle.write(content)


def _safe_join(root: Path, rel_path: str) -> Path:
    """Resolve *rel_path* under *root*, refusing anything that escapes it."""
    candidate = (root / rel_path).resolve()
    root_resolved = root.resolve()
    if root_resolved != candidate and root_resolved not in candidate.parents:
        raise OSError(f"sidecar path escapes the skill directory: {rel_path}")
    return candidate


def _tree_stats(root: Path) -> tuple[int, int]:
    files = 0
    total = 0
    for path in root.rglob("*"):
        if path.is_file():
            files += 1
            total += path.stat().st_size
    return files, total


# --------------------------------------------------------------------------- #
# Selection fidelity
# --------------------------------------------------------------------------- #


@dataclass
class SelectionCheck:
    """One message scored against the source and the installed file."""

    message: str
    expect_match: bool
    source_score: int
    installed_score: int

    @property
    def ok(self) -> bool:
        selected_source = self.source_score > 0
        selected_installed = self.installed_score > 0
        if self.expect_match:
            return selected_source and selected_installed
        return not selected_source and not selected_installed


def parse_installed_manifest(skill_md: str) -> dict:
    """Read back the frontmatter of an installed SKILL.md as LunarWing would."""
    try:
        import yaml
    except ImportError as exc:  # pragma: no cover - pyyaml ships in requirements
        raise SkillInstallError("pyyaml is required to verify installed skills") from exc

    stripped = skill_md.lstrip("\ufeff").lstrip("\r\n")
    if not stripped.startswith("---"):
        raise SkillInstallError("installed SKILL.md has no frontmatter")
    rest = stripped[3:]
    newline = rest.find("\n")
    if newline == -1:
        raise SkillInstallError("installed SKILL.md frontmatter is unterminated")
    body = rest[newline + 1 :]
    end = _closing_delimiter(body)
    if end is None:
        raise SkillInstallError("installed SKILL.md frontmatter is unterminated")
    try:
        manifest = yaml.safe_load(body[:end])
    except yaml.YAMLError as exc:
        raise SkillInstallError(f"installed SKILL.md frontmatter is invalid: {exc}") from exc
    if not isinstance(manifest, dict):
        raise SkillInstallError("installed SKILL.md frontmatter is not a mapping")
    return manifest


def _closing_delimiter(content: str) -> int | None:
    pos = 0
    for line in content.splitlines(keepends=True):
        if line.strip() == "---":
            return pos
        pos += len(line)
    return None


def score_manifest(manifest: dict, message: str) -> int:
    """Port of ``score_skill`` (``ic/src/skills/selector.rs``).

    Mirrors the registry's own post-load clamping (``enforce_limits``) so the
    installed file is scored with the same entries LunarWing would retain.
    """
    if not message:
        return 0
    activation = manifest.get("activation") or {}
    if not isinstance(activation, dict):
        activation = {}

    lower = message.lower()
    excludes = _limited(activation.get("exclude_keywords"), 20)
    if any(str(e).lower() in lower for e in excludes):
        return 0

    words = {_NON_ALNUM.sub("", w) for w in lower.split()}
    keyword_score = 0
    for keyword in _limited(activation.get("keywords"), 20):
        kw = str(keyword).lower()
        if kw in words:
            keyword_score += KEYWORD_EXACT_SCORE
        elif kw in lower:
            keyword_score += KEYWORD_SUBSTRING_SCORE

    tag_score = sum(TAG_SCORE for t in _limited(activation.get("tags"), 10) if str(t).lower() in lower)

    pattern_score = 0
    for pattern in _limited(activation.get("patterns"), 5):
        try:
            if re.search(str(pattern), message):
                pattern_score += PATTERN_SCORE
        except re.error:
            continue

    return (
        min(keyword_score, MAX_KEYWORD_SCORE)
        + min(tag_score, MAX_TAG_SCORE)
        + min(pattern_score, MAX_REGEX_SCORE)
    )


def _limited(value: object, cap: int) -> list:
    """Apply the registry's ``enforce_limits``: drop <3-byte entries, then cap."""
    if not isinstance(value, (list, tuple)):
        return []
    kept = [v for v in value if len(str(v).encode("utf-8", "surrogatepass")) >= 3]
    return kept[:cap]


def verify_selection(
    source_manifest: dict, installed_manifest: dict, messages: list[tuple[str, bool]]
) -> list[SelectionCheck]:
    """Score each ``(message, expect_match)`` against source and installed.

    The caller supplies at least one message that must select the skill and one
    that must not; a veto that disappears in the installed copy shows up as a
    failed ``SelectionCheck`` rather than a silently altered import.
    """
    checks: list[SelectionCheck] = []
    for message, expect_match in messages:
        checks.append(
            SelectionCheck(
                message=message,
                expect_match=expect_match,
                source_score=score_manifest(source_manifest, message),
                installed_score=score_manifest(installed_manifest, message),
            )
        )
    return checks


def compare_fields(source_manifest: dict, installed_manifest: dict) -> list[str]:
    """Report manifest fields that differ between source and installed copy."""
    differences: list[str] = []
    for key in ("name", "version", "description"):
        src = source_manifest.get(key)
        dst = installed_manifest.get(key)
        if src != dst:
            differences.append(f"{key}: source {src!r} != installed {dst!r}")

    src_activation = source_manifest.get("activation") or {}
    dst_activation = installed_manifest.get("activation") or {}
    if not isinstance(src_activation, dict):
        src_activation = {}
    if not isinstance(dst_activation, dict):
        dst_activation = {}
    for key in ("keywords", "exclude_keywords", "tags", "patterns"):
        src = _limited(src_activation.get(key), 20)
        dst = _limited(dst_activation.get(key), 20)
        if src != dst:
            differences.append(f"activation.{key}: source {src!r} != installed {dst!r}")
    src_budget = src_activation.get("max_context_tokens")
    dst_budget = dst_activation.get("max_context_tokens")
    if src_budget != dst_budget:
        differences.append(
            f"activation.max_context_tokens: source {src_budget!r} != installed {dst_budget!r}"
        )
    return differences
