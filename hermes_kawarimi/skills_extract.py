"""Read a Hermes ``skills/`` tree into ``HermesSkill`` source IR.

Pure, read-only. Never writes to the source.

Hermes skill layout (as produced by Hermes' own skill installer/authoring):

    skills/<name>/SKILL.md                 flat skill
    skills/<category>/<name>/SKILL.md      categorised skill
    skills/<category>/<name>/scripts/*     executable helpers
    skills/<category>/<name>/references/*  reference docs
    skills/<category>/<name>/templates/*   templates
    skills/<category>/<name>/assets/*      assets

A directory *is* a skill when it contains ``SKILL.md`` directly. Categorised
skills sit one level deeper, so the walker descends one extra level from each
top-level entry and treats any directory holding a ``SKILL.md`` as a skill.

**Why the walker does not simply mirror the directory tree:** LunarWing's skill
registry discovers with a single-level ``read_dir`` (``ic/src/skills/registry.rs``)
— a directory is a skill only if ``SKILL.md`` is *directly* inside it. A nested
``creative/volta-rp-ideas/SKILL.md`` would be invisible to it. The mapper
therefore flattens to ``skills/<name>/``; this module only records the true
source path so the report can show what will be flattened.

Symlinks are skipped (LunarWing rejects them outright).
"""

from __future__ import annotations

from pathlib import Path

from hermes_kawarimi.model import (
    SKILL_FILE_EMPTY,
    SKILL_FILE_OVERSIZED,
    SKILL_FILE_UNREADABLE,
    HermesAgentSnapshot,
    HermesSkill,
    HermesSkillFile,
)

# Sidecar directories worth copying verbatim. Anything else inside a skill dir
# is still recorded (so nothing is silently lost) but flagged as unexpected.
KNOWN_SIDECAR_DIRS = ("scripts", "references", "templates", "assets")

# Guard rails against pathological trees (a skill is a prompt, not a dataset).
MAX_SKILL_FILES = 200
MAX_FILE_BYTES = 2 * 1024 * 1024  # 2 MiB per file
MAX_SKILL_DEPTH = 3  # skills root -> [category] -> name -> files


def extract_skills(
    home: Path, snap: HermesAgentSnapshot, include_archived: bool = False
) -> None:
    """Populate ``snap.skills`` from ``<home>/skills`` (read-only).

    Dot-directories at the skills root (``.archive``, ``.trash``, ...) hold
    retired skills. They are skipped by default — importing them would resurrect
    everything the agent ever retired, and would blow through LunarWing's
    100-skill discovery cap. Pass ``include_archived=True`` to take them too.
    """
    skills_root = home / "skills"
    if not skills_root.is_dir():
        return

    for entry in sorted(skills_root.iterdir()):
        if entry.is_symlink():
            snap.warnings.append(f"skipped symlinked skill entry: {entry.name}")
            continue
        if not entry.is_dir():
            continue
        if entry.name.startswith(".") and not include_archived:
            snap.warnings.append(
                f"skipped archived skills directory: {entry.name}/ "
                f"(pass --include-archived to import)"
            )
            continue

        # Case 1: the top-level dir is itself a skill (flat layout).
        if (entry / "SKILL.md").is_file():
            _read_skill(entry, entry.name, entry.name, snap)
            continue

        # Case 2: a category dir — descend one level into its children.
        for child in sorted(entry.iterdir()):
            if child.is_symlink():
                snap.warnings.append(
                    f"skipped symlinked skill entry: {entry.name}/{child.name}"
                )
                continue
            if not child.is_dir():
                continue
            if child.name.startswith(".") and not include_archived:
                continue
            if (child / "SKILL.md").is_file():
                _read_skill(child, child.name, f"{entry.name}/{child.name}", snap)
            else:
                # A category dir with no skills inside is not an error, but a
                # nested-nested skill would be invisible to LunarWing — flag it.
                deeper = list(child.rglob("SKILL.md"))
                if deeper:
                    snap.warnings.append(
                        f"skill nested too deep for LunarWing discovery: "
                        f"{entry.name}/{child.name} (SKILL.md at "
                        f"{deeper[0].relative_to(skills_root)})"
                    )


def _read_skill(
    skill_dir: Path, dir_name: str, source_rel: str, snap: HermesAgentSnapshot
) -> None:
    skill_md = skill_dir / "SKILL.md"
    try:
        raw = skill_md.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        snap.warnings.append(f"could not read {source_rel}/SKILL.md: {exc}")
        return

    skill = HermesSkill(dir_name=dir_name, source_rel=source_rel, raw=raw)
    skill.frontmatter, skill.body, fm_warn = parse_frontmatter(raw)
    if fm_warn:
        skill.warnings.append(fm_warn)

    _collect_files(skill_dir, skill)

    if not skill.body.strip():
        skill.warnings.append("empty prompt body (LunarWing rejects these)")
    snap.skills.append(skill)


def _collect_files(skill_dir: Path, skill: HermesSkill) -> None:
    """Record every regular file in the skill dir, size-capped.

    A file whose text cannot be carried is still recorded, with the reason:
    an empty file, a non-UTF-8 asset and an oversized file are three different
    omissions, and the import has to be able to say which one it met.
    """
    count = 0
    for path in sorted(skill_dir.rglob("*")):
        if path.is_symlink() or not path.is_file():
            continue
        count += 1
        if count > MAX_SKILL_FILES:
            skill.warnings.append(
                f"file cap reached ({MAX_SKILL_FILES}); remaining files skipped"
            )
            break
        rel_path = path.relative_to(skill_dir).as_posix()
        try:
            size = path.stat().st_size
        except OSError as exc:
            skill.warnings.append(f"could not stat {path.name}: {exc}")
            continue
        if size > MAX_FILE_BYTES:
            skill.warnings.append(
                f"{path.name} is {size} bytes (> {MAX_FILE_BYTES}); content skipped"
            )
            skill.files.append(
                HermesSkillFile(
                    rel_path=rel_path,
                    content="",
                    size=size,
                    skipped_reason=SKILL_FILE_OVERSIZED,
                )
            )
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            # Binary sidecar (an image in assets/, say) — record it by size only.
            skill.files.append(
                HermesSkillFile(
                    rel_path=rel_path,
                    content="",
                    size=size,
                    skipped_reason=SKILL_FILE_UNREADABLE,
                )
            )
            continue
        skill.files.append(
            HermesSkillFile(
                rel_path=rel_path,
                content=text,
                size=size,
                skipped_reason=SKILL_FILE_EMPTY if not text else "",
            )
        )


# --------------------------------------------------------------------------- #
# Frontmatter parsing
# --------------------------------------------------------------------------- #


def parse_frontmatter(text: str) -> tuple[dict | None, str, str | None]:
    """Split a SKILL.md into (frontmatter mapping, body, warning).

    Uses PyYAML when available (it is, for every other part of this adapter);
    falls back to a flat ``key: value`` reader so the dry-run still works on a
    machine without PyYAML. Returns ``(None, whole_text, warning)`` when the
    file has no frontmatter at all.

    String fields keep their **source text**. ``yaml.safe_load`` resolves an unquoted
    ``version: 1.10`` to the float ``1.1`` and ``bins: [ON, OFF, 0010]`` to
    ``[True, False, 8]`` before the mapper ever sees them, and every one of
    those fields is a String in LunarWing's manifest — the migrated skill
    would carry a value the source never had. The integer prompt budget
    instead needs YAML's resolved value, including for non-decimal literals.
    """
    stripped = text.lstrip("\ufeff").lstrip("\r\n")
    if not stripped.startswith("---"):
        return None, text, "no YAML frontmatter (LunarWing needs one)"

    after_first = stripped[3:]
    nl = after_first.find("\n")
    if nl == -1:
        return None, text, "unterminated frontmatter"

    rest = after_first[nl + 1 :]
    end = _find_closing_delimiter(rest)
    if end is None:
        return None, text, "unterminated frontmatter"

    yaml_str = rest[:end]
    # ``end`` points at the start of the closing ``---`` line. Skip that whole
    # line (3 chars + the newline) to reach the body. Getting this wrong by one
    # silently prefixes the body with the delimiter's tail.
    after_delim = rest[end:]
    nl = after_delim.find("\n")
    body = after_delim[nl + 1 :] if nl != -1 else ""

    try:
        import yaml
    except ImportError:
        return _parse_flat_yaml(yaml_str), body, None

    class FrontmatterLoader(yaml.SafeLoader):
        """Keep SafeLoader's keys, merge precedence and tag validation."""

        def construct_mapping(self, node, deep=False):
            # SafeLoader flattens << into node.value before construction.
            # Replay in the same order so an explicit override always wins,
            # even when a scalar was replaced by a mapping or vice versa.
            values = super().construct_mapping(node, deep=deep)
            for key_node, value_node in node.value:
                key = self.construct_object(key_node, deep=deep)
                if key != "max_context_tokens":
                    value = self.construct_object(value_node, deep=deep)
                    values[key] = self._source_value(value_node, value)
            return values

        def construct_sequence(self, node, deep=False):
            values = super().construct_sequence(node, deep=deep)
            return [self._source_value(child, value) for child, value in zip(node.value, values)]

        @staticmethod
        def _source_value(node, value):
            # Quoting and escapes are already decoded. Keep an empty YAML
            # value absent, but preserve a literal `null` in a string list.
            if isinstance(node, yaml.ScalarNode) and node.value:
                return node.value
            return value

    try:
        data = yaml.load(yaml_str, Loader=FrontmatterLoader)
        if not isinstance(data, dict):
            return None, body, "frontmatter is not a mapping"
        return data, body, None
    except Exception as exc:  # yaml.YAMLError and friends
        return None, body, f"invalid YAML frontmatter: {exc}"


def _find_closing_delimiter(content: str) -> int | None:
    pos = 0
    for line in content.splitlines(keepends=True):
        if line.strip() == "---":
            return pos
        pos += len(line)
    return None


def _parse_flat_yaml(yaml_str: str) -> dict:
    """Best-effort flat ``key: value`` reader (no PyYAML installed)."""
    data: dict = {}
    for line in yaml_str.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if line.startswith((" ", "\t")):
            continue  # nested block — not modelled by the fallback
        key, sep, value = line.partition(":")
        if not sep:
            continue
        data[key.strip()] = value.strip().strip("\"'")
    return data
