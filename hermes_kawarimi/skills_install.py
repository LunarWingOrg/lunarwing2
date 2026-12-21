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
import sys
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

# Mirrors ic/src/skills/mod.rs :: enforce_limits
MAX_KEYWORDS_PER_SKILL = 20
MAX_TAGS_PER_SKILL = 10
MAX_PATTERNS_PER_SKILL = 5
MIN_KEYWORD_TAG_LENGTH = 3  # UTF-8 bytes: Rust compares String::len()

# Mirrors ic/src/skills/registry.rs — a SKILL.md above this is rejected outright.
MAX_PROMPT_FILE_SIZE = 64 * 1024

# Mirrors ic/src/config/skills.rs :: SkillsConfig::default(). The daemon reads
# SKILLS_MAX_ACTIVE / SKILLS_MAX_CONTEXT_TOKENS from the tenant env; these are
# what an unconfigured tenant resolves to.
DEFAULT_MAX_ACTIVE_SKILLS = 3
DEFAULT_MAX_CONTEXT_TOKENS = 4000
_USIZE_MAX = 2 * sys.maxsize + 1

# The stock Engine V2 orchestrator passes a fixed literal budget to
# ``select_skills`` and ignores SKILLS_MAX_CONTEXT_TOKENS (#1255).
ENGINE_V2_MAX_CONTEXT_TOKENS = 4000

# Mirrors ic/src/skills/mod.rs :: default_max_context_tokens, applied by serde
# when a manifest omits the field.
DEFAULT_SKILL_CONTEXT_TOKENS = 2000

# Mirrors ic/src/skills/mod.rs
_SKILL_NAME_RE = re.compile(r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$")

# Rust's ``trim_matches(|c| !c.is_alphanumeric())`` trims only the *ends* of a
# word, so an interior hyphen ("k8s-deploy") survives and still matches its
# keyword exactly. ``[\W_]`` is the Python spelling of "not alphanumeric"
# (Rust's is_alphanumeric excludes the underscore too).
_WORD_TRIM = re.compile(r"^[\W_]+|[\W_]+$", re.UNICODE)


def _rust_words(message_lower: str) -> list[str]:
    """Split like Rust's ``split_whitespace`` and trim like ``trim_matches``.

    Python's ``str.split()`` splits on Unicode whitespace that Rust does not
    (U+0085, U+2028, U+2029), so those are separated out explicitly; otherwise a
    message containing one would be scored against the wrong word boundaries.
    """
    text = message_lower.replace("\u0085", " ").replace("\u2028", " ").replace("\u2029", " ")
    return [_WORD_TRIM.sub("", word) for word in text.split()]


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

    # Ancestors are validated *before* anything is created: mkdir(parents=True)
    # would happily follow a symlinked parent and create the tree somewhere
    # else entirely.
    _reject_symlinked_ancestors(skills_dir)
    created_ancestors = [p for p in skills_dir.parents if not p.exists()]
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

    # skills_dir itself is normalized too. Under a restrictive umask it would
    # otherwise stay 0700 root:root and the tenant daemon could not read the
    # skills it was just given — and the same applies to any ancestor this call
    # had to create, which the daemon also has to traverse.
    for path in [*created_ancestors, skills_dir]:
        dir_note = _normalize_modes(path, uid, gid, recursive=False)
        if dir_note:
            report.warnings.append(f"{path}: {dir_note}")

    for skill in installable:
        try:
            installed = _install_one(skill, skills_dir, uid, gid)
        except OSError as exc:
            report.rejected.append(f"{skill.source_rel}: write failed: {exc}")
            continue
        report.installed.append(installed)
        report.warnings.extend(f"{skill.name}: {w}" for w in installed.warnings)

    return report


def _reject_symlinked_ancestors(path: Path) -> None:
    """Refuse to create anything under a symlinked ancestor.

    ``mkdir(parents=True)`` follows symlinks, so a tenant-owned tree that
    already contains one would let this import write outside the skills
    directory. ``path`` itself is checked by the caller after creation.
    """
    ancestors = list(reversed(path.parents))
    for ancestor in ancestors:
        if ancestor.is_symlink():
            raise SkillInstallError(
                f"{ancestor} is a symlink — refusing to create {path} through it"
            )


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
    backup: Path | None = None
    try:
        _write_tree(staged, skill)
        # mkdtemp is 0700 and the files are root's: the daemon runs as the
        # tenant account and could not read either. Widen before publishing.
        ownership_note = _normalize_modes(staged, uid, gid)
        # Swap through a sibling backup rename rather than deleting first: a
        # plain rmtree would leave dest missing if the replace then failed, and
        # os.replace onto a regular file raises NotADirectoryError.
        if dest.exists() or dest.is_symlink():
            backup = skills_dir / f".{skill.name}.old.{os.getpid()}"
            if backup.exists() or backup.is_symlink():
                shutil.rmtree(backup, ignore_errors=True)
            os.replace(dest, backup)
        os.replace(staged, dest)
    except BaseException:
        shutil.rmtree(staged, ignore_errors=True)
        if backup is not None and not dest.exists():
            # Nothing took dest's place, so put the previous install back.
            try:
                os.replace(backup, dest)
            except OSError:
                pass
        raise
    if backup is not None:
        shutil.rmtree(backup, ignore_errors=True)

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


def _normalize_modes(
    root: Path, uid: int | None, gid: int | None, recursive: bool = True
) -> str | None:
    """Make the tree readable by the tenant daemon, not just by root.

    Returns a note when ownership could not be transferred. A non-root import
    (a dry run into a scratch dir, a rehearsal) cannot give files away, and the
    modes above already made the tree readable, so that is a warning rather than
    a failed install.
    """
    note: str | None = None
    paths = [root, *root.rglob("*")] if recursive else [root]
    for path in paths:
        try:
            os.chmod(path, 0o755 if path.is_dir() else 0o644)
        except OSError as exc:
            note = f"could not chmod {path}: {exc}"
            continue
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


def prompt_content(skill_md: str) -> str | None:
    """The body LunarWing would load as ``prompt_content``, or ``None``.

    Port of ``parse_skill_md`` (``ic/src/skills/parser.rs``): strip a BOM and
    leading newlines, require an opening ``---`` line, find the closing ``---``
    on its own line, then take everything after that line with leading newlines
    removed. ``None`` means the file is not parseable at all, so the caller must
    not report a reachability verdict for it.
    """
    content = skill_md.removeprefix("\ufeff").lstrip("\n\r")
    if not content.startswith("---"):
        return None
    after_first = content[3:]
    newline = after_first.find("\n")
    if newline == -1:
        return None
    body = after_first[newline + 1 :]
    end = _closing_delimiter(body)
    if end is None:
        return None
    after_yaml = body[end:]
    line_end = after_yaml.find("\n")
    prompt = after_yaml[line_end + 1 :] if line_end != -1 else ""
    return prompt.lstrip("\n")


def _declared_budget(manifest: dict) -> int:
    """The manifest's declared budget, or the serde default when absent.

    ``ActivationCriteria`` deserializes a missing ``max_context_tokens`` as
    ``default_max_context_tokens`` (``ic/src/skills/mod.rs``), so an omitted
    field is not a zero budget. A non-integer value cannot come from a parsed
    manifest and falls back the same way rather than guessing a number.
    """
    activation = manifest.get("activation") or {}
    if not isinstance(activation, dict):
        return DEFAULT_SKILL_CONTEXT_TOKENS
    declared = activation.get("max_context_tokens")
    if isinstance(declared, bool) or not isinstance(declared, int):
        return DEFAULT_SKILL_CONTEXT_TOKENS
    return declared


def skill_context_token_cost(manifest: dict, body: str) -> int:
    """Port of ``skill_context_token_cost`` (``ic/src/skills/selector.rs``).

    A prompt more than twice the declared budget costs its real estimate
    instead, and the cost is never zero, so a declared ``0`` cannot bypass
    budgeting. Only the native selector uses the prompt estimate.
    """
    declared = _declared_budget(manifest)
    approx = len(body.encode("utf-8")) // 4
    raw = approx if approx > declared * 2 else declared
    return max(raw, 1)


def engine_v2_token_cost(manifest: dict) -> int:
    """Cost Engine V2's stock ``select_skills`` charges for this skill.

    The bridge copies the loaded declaration, including the serde default,
    into V2 metadata. The orchestrator's 1000 fallback for absent metadata
    therefore doesn't apply to these imports.
    """
    return max(_declared_budget(manifest), 1)


def effective_budget(env: dict[str, str]) -> tuple[int | None, int | None]:
    """Resolve native slots and tokens, marking invalid settings with ``None``.

    ``parse_optional_env::<usize>`` defaults only absent or empty values.
    Invalid settings fail daemon configuration; the importer must warn.
    """
    return (
        _optional_usize(env.get("SKILLS_MAX_ACTIVE"), DEFAULT_MAX_ACTIVE_SKILLS),
        _optional_usize(env.get("SKILLS_MAX_CONTEXT_TOKENS"), DEFAULT_MAX_CONTEXT_TOKENS),
    )


def _optional_usize(raw: str | None, default: int) -> int | None:
    if raw is None or raw == "":
        return default
    if not re.fullmatch(r"\+?[0-9]+", raw):
        return None
    digits = raw.removeprefix("+").lstrip("0") or "0"
    if len(digits) > len(str(_USIZE_MAX)):
        return None
    value = int(digits)
    return value if value <= _USIZE_MAX else None


def unreachable_reason(
    manifest: dict, body: str, *, max_context_tokens: int | None, max_active_skills: int | None
) -> str | None:
    """Report a discovery rejection or the selector(s) whose limits exclude a skill.

    ``None`` means no known rejection or skip. Invalid native settings are
    reported once per tenant by the loader. A fit never guarantees selection.
    """
    declared = _declared_budget(manifest)
    if not 0 <= declared <= _USIZE_MAX:
        return "rejected at discovery: activation.max_context_tokens is outside the usize range"

    # registry.rs rejects a positive declaration when the estimate exceeds
    # twice that value. In exactly this case the native cost is the estimate.
    native_cost = skill_context_token_cost(manifest, body)
    if declared > 0 and native_cost > 2 * declared:
        return (
            f"rejected at discovery: estimated {native_cost} tokens exceed twice "
            f"the declared max_context_tokens={declared}"
        )

    # Stock V2 always has three slots and a fixed budget (#1255).
    v2_cost = engine_v2_token_cost(manifest)
    v2_fits = v2_cost <= ENGINE_V2_MAX_CONTEXT_TOKENS
    native_fits = None
    if max_active_skills is not None and max_context_tokens is not None:
        native_fits = max_active_skills > 0 and native_cost <= max_context_tokens
    if native_fits is not False and v2_fits:
        return None

    native = "indeterminate"
    if native_fits is not None:
        native = (
            f"{'fits' if native_fits else 'skipped'} (token cost {native_cost}, "
            f"SKILLS_MAX_ACTIVE={max_active_skills}, "
            f"SKILLS_MAX_CONTEXT_TOKENS={max_context_tokens})"
        )
    return (
        f"native selector: {native}; stock Engine V2: {'fits' if v2_fits else 'skipped'} "
        f"(token cost {v2_cost}, fixed max_tokens={ENGINE_V2_MAX_CONTEXT_TOKENS})"
    )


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
    installed file is scored with the same entries LunarWing would retain, and
    follows the Rust word match exactly: ``split_whitespace`` then
    ``trim_matches(|c| !c.is_alphanumeric())``, compared against the *lowercased
    keyword unchanged*. Stripping non-alphanumerics from the keyword too (the
    old behaviour) made ``k8s-deploy`` score as a substring instead of an exact
    word match, and an all-Unicode keyword collapse into an empty string that
    matched everything.
    """
    if not message:
        return 0
    activation = manifest.get("activation") or {}
    if not isinstance(activation, dict):
        activation = {}

    lower = message.lower()
    excludes = _limited(activation.get("exclude_keywords"), MAX_KEYWORDS_PER_SKILL)
    if any(str(e).lower() in lower for e in excludes):
        return 0

    words = _rust_words(lower)
    keyword_score = 0
    for keyword in _limited(activation.get("keywords"), MAX_KEYWORDS_PER_SKILL):
        kw = str(keyword).lower()
        if kw in words:
            keyword_score += KEYWORD_EXACT_SCORE
        elif kw in lower:
            keyword_score += KEYWORD_SUBSTRING_SCORE

    tag_score = sum(
        TAG_SCORE
        for t in _limited(activation.get("tags"), MAX_TAGS_PER_SKILL)
        if str(t).lower() in lower
    )

    pattern_score = 0
    for pattern in _limited(activation.get("patterns"), MAX_PATTERNS_PER_SKILL):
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
    """Apply the registry's ``enforce_limits`` truncation to one list field.

    ``enforce_limits`` caps each field but does not drop short entries from
    ``patterns`` (an ``ab`` regex is kept and scores 20 when it matches), so
    this only truncates. ``skills_mapper`` already drops <3-byte keywords and
    tags, mirroring ``MIN_KEYWORD_TAG_LENGTH``; scoring a manifest that still
    holds one must not filter it here, or the port would disagree with Rust.
    """
    if not isinstance(value, (list, tuple)):
        return []
    return list(value)[:cap]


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


def source_manifest(frontmatter: dict | None) -> dict:
    """Render a Hermes frontmatter mapping as the LunarWing manifest it implies.

    Scoring the *original* source needs LunarWing's field semantics, not
    Hermes'. This applies the same translation ``skills_mapper`` does —
    keywords from ``triggers``/``keywords``/..., synthesized when absent, and
    ``enforce_limits`` — but keeps ``enforce_limits``' ordering exactly: the
    registry filters short entries *before* truncating to the cap, so filtering
    after truncation would score a different set of entries than LunarWing
    would load.
    """
    fm = dict(frontmatter or {})
    activation = fm.get("activation")
    if not isinstance(activation, dict):
        activation = {**fm, "keywords": _source_keywords(fm)}

    out = {
        "name": fm.get("name"),
        "version": fm.get("version"),
        "description": fm.get("description"),
        "activation": {
            "keywords": _source_entries(activation.get("keywords"), MAX_KEYWORDS_PER_SKILL),
            "exclude_keywords": _source_entries(
                activation.get("exclude_keywords"), MAX_KEYWORDS_PER_SKILL
            ),
            "tags": _source_entries(activation.get("tags"), MAX_TAGS_PER_SKILL),
            "patterns": _limited(activation.get("patterns"), MAX_PATTERNS_PER_SKILL),
            "max_context_tokens": activation.get("max_context_tokens"),
        },
    }
    return out


def _source_keywords(fm: dict) -> list[str]:
    """The keywords Hermes declares, or what the mapper would synthesize."""
    keywords: list[str] = []
    for key in ("triggers", "trigger", "keywords", "activation_keywords", "commands"):
        raw = fm.get(key)
        if isinstance(raw, (list, tuple)):
            keywords.extend(str(v) for v in raw)
        elif isinstance(raw, str) and raw.strip():
            keywords.append(raw.strip())
    if keywords:
        return keywords

    synthesized: list[str] = []
    for part in re.split(r"[-_\s]+", str(fm.get("name") or "")):
        if len(part) >= 3:
            synthesized.append(part.lower())
    return synthesized


def _source_entries(value: object, cap: int) -> list[str]:
    """``enforce_limits`` for one source field: filter short, then truncate."""
    if not isinstance(value, (list, tuple)):
        return []
    kept = [
        v for v in value if len(str(v).encode("utf-8", "surrogatepass")) >= MIN_KEYWORD_TAG_LENGTH
    ]
    return kept[:cap]


def compare_fields(source_manifest: dict, installed_manifest: dict) -> list[str]:
    """Report manifest fields that differ between source and installed copy.

    Both sides are compared *after* the registry's own ``enforce_limits``, so a
    difference means the installed skill would score differently from the
    source, not merely that one side carries an entry the loader would drop.
    """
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
    for key, cap in (
        ("keywords", MAX_KEYWORDS_PER_SKILL),
        ("exclude_keywords", MAX_KEYWORDS_PER_SKILL),
        ("tags", MAX_TAGS_PER_SKILL),
        ("patterns", MAX_PATTERNS_PER_SKILL),
    ):
        src = _limited(src_activation.get(key), cap)
        dst = _limited(dst_activation.get(key), cap)
        if src != dst:
            differences.append(f"activation.{key}: source {src!r} != installed {dst!r}")
    src_budget = src_activation.get("max_context_tokens")
    dst_budget = dst_activation.get("max_context_tokens")
    if src_budget != dst_budget:
        differences.append(
            f"activation.max_context_tokens: source {src_budget!r} != installed {dst_budget!r}"
        )
    return differences
