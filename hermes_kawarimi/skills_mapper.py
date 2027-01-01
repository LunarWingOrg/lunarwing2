"""Translate Hermes skills into LunarWing ``MappedSkill`` rows.

Pure and deterministic: same input -> byte-identical output.

The two frontmatter contracts differ:

Hermes (rich, permissive)::

    name, description, version, platforms, author, license, metadata,
    prerequisites, tags, dependencies, triggers/trigger, ... (15+ one-off keys)

LunarWing (``ic/src/skills/mod.rs`` — strict, small)::

    name: str                  # required, ^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$
    version: str = "0.0.0"
    description: str = ""
    activation:
      keywords: [str]          # capped 20, each >= 3 UTF-8 bytes
      exclude_keywords: [str]  # capped 20, each >= 3 UTF-8 bytes
      patterns: [str]          # regex
      tags: [str]              # capped 10, each >= 3 UTF-8 bytes
      max_context_tokens: int = 2000
    metadata:
      openclaw:
        requires: { bins: [], env: [], config: [] }

Hermes-only keys are dropped (LunarWing ignores unknown fields, but dropping
them keeps the emitted file honest about what actually took effect).

**Flattening.** LunarWing discovers skills with a single-level ``read_dir``, so
``creative/volta-rp-ideas`` must land as ``skills/volta-rp-ideas``. The category
is recorded in ``source_rel`` for the report and is otherwise dropped.
"""

from __future__ import annotations

import json
import re

from hermes_kawarimi.model import (
    SKILL_FILE_EMPTY,
    HermesSkill,
    HermesSkillFile,
    MappedSkill,
)

# Mirrors ic/src/skills/mod.rs
SKILL_NAME_PATTERN = re.compile(r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$")
MAX_KEYWORDS_PER_SKILL = 20
MAX_TAGS_PER_SKILL = 10
MIN_KEYWORD_TAG_LENGTH = 3  # in UTF-8 bytes, like Rust's String::len()
DEFAULT_MAX_CONTEXT_TOKENS = 2000

# Hermes frontmatter keys LunarWing has no home for.
DROPPED_KEYS = (
    "platforms",
    "author",
    "license",
    "prerequisites",
    "dependencies",
    "source_url",
    "ingested",
    "compatibility",
    "setup",
    "required_credential_files",
    "model",
    "tools",
    "stt",
    "typography",
    "spacing",
    "rounded",
    "colors",
    "patterns",
    "components",
    "title",
    "category",
)

# Keys whose values make reasonable activation keywords.
KEYWORD_SOURCE_KEYS = ("triggers", "trigger", "keywords")


# Skipped skills lose their MappedSkill row, so their warnings ride here until
# ``map_skills`` drains them into the global list.
_SKIPPED_WARNINGS: list[tuple[HermesSkill, list[str]]] = []


def _carry_skip_warnings(skill: HermesSkill, warnings: list[str]) -> None:
    """Park a skipped skill's warnings so ``map_skills`` can report them."""
    _SKIPPED_WARNINGS.append((skill, list(warnings)))


def _drain_skipped() -> list[str]:
    out: list[str] = []
    for skill, warnings in _SKIPPED_WARNINGS:
        out.extend(f"{skill.source_rel}: {w}" for w in warnings)
    _SKIPPED_WARNINGS.clear()
    return out


def map_skills(skills: list[HermesSkill]) -> tuple[list[MappedSkill], list[str]]:
    """Map every Hermes skill; return (mapped, global warnings)."""
    mapped: list[MappedSkill] = []
    warnings: list[str] = []
    seen: dict[str, str] = {}
    _SKIPPED_WARNINGS.clear()

    for skill in skills:
        row = map_skill(skill)
        if row is None:
            continue
        if row.name in seen:
            # Two skills with the same dir name would collide once flattened.
            row.warnings.append(
                f"name collision: '{row.name}' already taken by {seen[row.name]}"
            )
        else:
            seen[row.name] = skill.source_rel
        mapped.append(row)

    warnings.extend(_drain_skipped())
    return mapped, warnings


def map_skill(skill: HermesSkill) -> MappedSkill | None:
    """Map one Hermes skill, or ``None`` when it cannot be a LunarWing skill."""
    fm = skill.frontmatter or {}
    warnings = list(skill.warnings)

    # Normalize source text before deriving, filtering or deduplicating keywords.
    # A broken requirement must skip the skill, not silently weaken its gate.
    try:
        name = _scalar_text(fm.get("name") or skill.dir_name).strip()
        version = _scalar_text(fm.get("version") or "0.0.0").strip() or "0.0.0"
        description = _scalar_text(fm.get("description") or "").strip()
        activation, act_warnings = _build_activation(fm, name, description)
        requires = _build_requires(fm)
    except UnicodeDecodeError:
        warnings.append("unpaired Unicode surrogate in frontmatter — skill skipped")
        _carry_skip_warnings(skill, warnings)
        return None

    # --- name ---------------------------------------------------------------
    if not SKILL_NAME_PATTERN.match(name):
        fallback = _slugify(skill.dir_name)
        if SKILL_NAME_PATTERN.match(fallback):
            warnings.append(f"invalid name '{name}' -> '{fallback}'")
            name = fallback
        else:
            warnings.append(f"unusable skill name '{name}' — skill skipped")
            _carry_skip_warnings(skill, warnings)
            return None
    # Flattening is about the source path losing its category level, which is
    # what LunarWing's single-level discovery requires.
    if "/" in skill.source_rel:
        warnings.append(
            f"flattened '{skill.source_rel}' -> skills/{name}/ (category dropped)"
        )
    elif name != skill.dir_name:
        warnings.append(f"directory '{skill.dir_name}' becomes name '{name}'")

    # --- body ---------------------------------------------------------------
    body = skill.body if skill.frontmatter is not None else skill.raw
    if not body.strip():
        warnings.append("empty prompt body — LunarWing rejects this skill")
        _carry_skip_warnings(skill, warnings)
        return None

    warnings.extend(act_warnings)
    if not description:
        warnings.append("no description (LunarWing allows it, but selection is worse)")

    frontmatter = _render_frontmatter(
        name=name,
        version=version,
        description=description,
        activation=activation,
        requires=requires,
    )
    skill_md = f"---\n{frontmatter}---\n\n{body.lstrip(chr(10))}"

    sidecars = {
        f.rel_path: f.content
        for f in skill.files
        if f.rel_path != "SKILL.md" and f.content
    }

    # A sidecar with no text cannot be written, but it must not vanish from the
    # report: the installed skill would be missing a file its prompt may name,
    # and the selection check reads SKILL.md alone, so nothing else notices.
    omitted = _omitted_sidecars(skill.files)
    if omitted:
        detail = "; ".join(f"{path} [{why}]" for path, why in omitted.items())
        warnings.append(f"{len(omitted)} sidecar file(s) not installed: {detail}")

    dropped = [k for k in fm if k in DROPPED_KEYS]
    if dropped:
        warnings.append(f"dropped Hermes-only keys: {', '.join(sorted(dropped))}")

    return MappedSkill(
        name=name,
        source_rel=skill.source_rel,
        skill_md=skill_md,
        sidecars=sidecars,
        skipped_sidecars=omitted,
        keywords=list(activation["keywords"]),
        warnings=warnings,
        source_frontmatter=fm or None,
    )


def _omitted_sidecars(files: list[HermesSkillFile]) -> dict[str, str]:
    """Sidecar paths the write path cannot carry, mapped to why.

    ``rel_path -> reason``. ``SKILL.md`` is excluded: it is rendered from the
    manifest and body, not copied as a sidecar. The reason comes from the
    extractor, falling back to "empty" for a file collected before this field
    existed and for a text file that really is empty.
    """
    omitted: dict[str, str] = {}
    for entry in files:
        if entry.rel_path == "SKILL.md" or entry.content:
            continue
        reason = entry.skipped_reason or SKILL_FILE_EMPTY
        omitted[entry.rel_path] = f"{reason} ({entry.size} bytes)"
    return omitted


# --------------------------------------------------------------------------- #
# Activation
# --------------------------------------------------------------------------- #


def _build_activation(fm: dict, name: str, description: str) -> tuple[dict, list[str]]:
    """Build a LunarWing ``activation`` block from Hermes frontmatter."""
    warnings: list[str] = []
    existing = fm.get("activation")
    if isinstance(existing, dict):
        # Already LunarWing-shaped: pass through, clamped.
        return _clamp_activation(existing, warnings), warnings

    keywords: list[str] = []
    for key in KEYWORD_SOURCE_KEYS:
        raw = fm.get(key)
        if raw:
            keywords.extend(_literal_strings(raw))

    if not keywords:
        # Synthesize from the name and description so the skill is selectable.
        synthesized = _synthesize_keywords(name, description)
        if synthesized:
            keywords = synthesized
            warnings.append(
                f"no triggers/keywords in source — synthesized {len(synthesized)} "
                f"from name/description"
            )
        else:
            warnings.append(
                "no activation keywords and none could be synthesized — "
                "skill will only load when named explicitly"
            )

    # Apply the same field-specific normalization to flat and nested inputs.
    return _clamp_activation({**fm, "keywords": keywords}, warnings), warnings


def _clamp_activation(activation: dict, warnings: list[str]) -> dict:
    """Apply LunarWing's own limits, reporting anything it would drop.

    The minimum length is counted in **UTF-8 bytes**, matching the consumer:
    ``ActivationCriteria::enforce_limits`` (``ic/src/skills/mod.rs``) compares
    ``String::len()``, which is bytes, not ``chars().count()``. Counting Python
    characters here used to drop short-Unicode entries LunarWing keeps — a
    two-character exclusion keyword is a live veto there.
    """
    out = {
        "keywords": [],
        "exclude_keywords": [],
        "patterns": [],
        "tags": [],
        "max_context_tokens": _as_int(
            activation.get("max_context_tokens"), DEFAULT_MAX_CONTEXT_TOKENS
        ),
    }

    for field_name, cap in (
        ("keywords", MAX_KEYWORDS_PER_SKILL),
        ("exclude_keywords", MAX_KEYWORDS_PER_SKILL),
        ("tags", MAX_TAGS_PER_SKILL),
    ):
        # The selector matches literal substrings: "非 " must not veto "非常".
        raw = _literal_strings(activation.get(field_name))
        kept = [v for v in raw if _utf8_len(v) >= MIN_KEYWORD_TAG_LENGTH]
        short = [v for v in raw if _utf8_len(v) < MIN_KEYWORD_TAG_LENGTH]
        if short:
            warnings.append(
                f"{field_name}: dropped too-short entries {short} "
                f"(min {MIN_KEYWORD_TAG_LENGTH} UTF-8 bytes)"
            )
        if len(kept) > cap:
            warnings.append(f"{field_name}: {len(kept)} -> {cap} (LunarWing cap)")
            kept = kept[:cap]
        out[field_name] = _dedupe(kept)

    out["patterns"] = _as_str_list(activation.get("patterns"))
    return out


def _synthesize_keywords(name: str, description: str) -> list[str]:
    """Choose candidates by character count, independent of the byte limit."""
    words: list[str] = []
    for part in re.split(r"[-_\s]+", name):
        if len(part) >= 3:
            words.append(part.lower())

    # Stable longest-first sort: ties at the cap keep their first source order.
    desc_words = [
        w.strip(".,;:()[]\"'").lower()
        for w in re.split(r"\s+", description)
    ]
    desc_words = [w for w in desc_words if len(w) >= 5 and w.isalpha()]
    words.extend(sorted(_dedupe(desc_words), key=len, reverse=True)[:8])

    return _dedupe(words)[:MAX_KEYWORDS_PER_SKILL]


# --------------------------------------------------------------------------- #
# Gating
# --------------------------------------------------------------------------- #


def _build_requires(fm: dict) -> dict:
    """Extract ``metadata.openclaw.requires`` from Hermes' frontmatter."""
    requires = {"bins": [], "env": [], "config": []}

    meta = fm.get("metadata")
    if isinstance(meta, dict):
        openclaw = meta.get("openclaw")
        if isinstance(openclaw, dict):
            req = openclaw.get("requires")
            if isinstance(req, dict):
                for key in requires:
                    requires[key] = _as_str_list(req.get(key))

    # Hermes' own prerequisite-ish keys map onto the same gating slots.
    if not requires["bins"]:
        requires["bins"] = _as_str_list(fm.get("prerequisites"))
    if not requires["config"]:
        requires["config"] = _as_str_list(fm.get("required_credential_files"))

    return requires


# --------------------------------------------------------------------------- #
# Rendering
# --------------------------------------------------------------------------- #


def _render_frontmatter(
    name: str, version: str, description: str, activation: dict, requires: dict
) -> str:
    lines = [
        f"name: {_yaml_scalar(name)}",
        f"version: {_yaml_scalar(version)}",
        f"description: {_yaml_scalar(description)}",
    ]

    lines.append("activation:")
    for field_name in ("keywords", "exclude_keywords", "patterns", "tags"):
        values = activation.get(field_name) or []
        if values:
            lines.append(f"  {field_name}:")
            lines.extend(f"    - {_yaml_scalar(v)}" for v in values)
    lines.append(f"  max_context_tokens: {activation['max_context_tokens']}")

    if any(requires.get(k) for k in ("bins", "env", "config")):
        lines.append("metadata:")
        lines.append("  openclaw:")
        lines.append("    requires:")
        for key in ("bins", "env", "config"):
            values = requires.get(key) or []
            if values:
                lines.append(f"      {key}:")
                lines.extend(f"        - {_yaml_scalar(v)}" for v in values)

    return "\n".join(lines) + "\n"


# Plain (unquoted) YAML is emitted only for values that provably load back as
# the same string. Everything else goes through JSON string syntax, which is a
# subset of YAML's double-quoted style.
_SAFE_PLAIN = re.compile(r"[A-Za-z0-9][A-Za-z0-9 ._/-]*")
# A digit-leading plain scalar resolves to a number or a timestamp unless it is
# an unambiguously dotted version (``1.2.3``) — ``1.10``, ``2024``, ``0x1f``
# and ``2024-01-01`` all resolve to something that is not a string.
_SAFE_PLAIN_VERSION = re.compile(r"[0-9]+(?:\.[0-9]+){2,}")
# YAML 1.1 booleans/nulls; quoting them keeps ``yaml.safe_load`` (and any other
# YAML 1.1 reader) from handing the manifest a non-string.
_RESERVED_WORDS = frozenset(
    {
        "true", "false", "yes", "no", "on", "off", "null", "y", "n", "~",
        ".true", ".false", ".null", ".inf", ".nan",
    }
)
_ASCII_DIGITS = frozenset("0123456789")


def _build_escapes() -> dict[int, str]:
    """YAML double-quoted escapes for the characters JSON emits literally.

    ``json.dumps`` leaves DEL, the C1 controls (including NEL U+0085), LS
    U+2028, PS U+2029 and the U+FFFE/U+FFFF noncharacters raw. YAML 1.1 treats
    NEL/LS/PS as line breaks, and raw controls can also fail scanning.
    """
    table: dict[int, str] = {}
    code_points = [
        *range(0x7F, 0xA0),
        0x2028,
        0x2029,
        0xFFFE,
        0xFFFF,
    ]
    for cp in code_points:
        table[cp] = f"\\x{cp:02x}" if cp < 0x100 else f"\\u{cp:04x}"
    return table


_ESCAPES = _build_escapes()


def _is_plain_safe(text: str) -> bool:
    """True when ``text`` can be emitted unquoted and still load as itself."""
    if text != text.strip():
        return False
    if text.lower() in _RESERVED_WORDS:
        return False
    if _SAFE_PLAIN.fullmatch(text) is None:
        return False
    # Leading indicators (``- ``, ``? ``, ``: ``, ``,``, ``#``, ...) are all
    # excluded by the pattern above; only number-looking scalars remain.
    if text[0] in _ASCII_DIGITS:
        return _SAFE_PLAIN_VERSION.fullmatch(text) is not None
    return True


def _yaml_scalar(value: object) -> str:
    """Render a YAML scalar that loads back as the same Unicode text."""
    text = _scalar_text(value)
    if text == "":
        return '""'
    if _is_plain_safe(text):
        return text
    return json.dumps(text, ensure_ascii=False).translate(_ESCAPES)


# --------------------------------------------------------------------------- #
# helpers
# --------------------------------------------------------------------------- #


_SURROGATE = re.compile(r"[\ud800-\udfff]")


def _scalar_text(value: object) -> str:
    """Combine JSON-style surrogate pairs left by PyYAML in quoted scalars."""
    text = str(value)
    if _SURROGATE.search(text):
        # libyaml rejects individual surrogate escapes. Strict UTF-16 decoding
        # combines adjacent pairs and rejects lone or misordered code units.
        return text.encode("utf-16-le", "surrogatepass").decode("utf-16-le")
    return text


def _utf8_len(text: str) -> int:
    """Length in UTF-8 bytes — the unit LunarWing's limit check measures.

    ``ActivationCriteria::enforce_limits`` uses ``String::len()``, so a
    two-character CJK keyword is six bytes there but two characters here.
    Surrogates are combined first by :func:`_scalar_text`; an unpaired one is
    rejected upstream, before this is reached.
    """
    return len(text.encode("utf-8", "surrogatepass"))


def _slugify(value: str) -> str:
    slug = re.sub(r"[^a-zA-Z0-9._-]+", "-", value.strip()).strip("-.")
    return slug[:64]


def _literal_strings(value: object) -> list[str]:
    """Normalize Unicode without stripping boundaries or hiding short entries."""
    items = value if isinstance(value, (list, tuple, set)) else [value]
    return [_scalar_text(item) for item in items if item is not None]


def _as_str_list(value: object) -> list[str]:
    """Trim patterns and prerequisites and ignore blank entries."""
    return [text for item in _literal_strings(value) if (text := item.strip())]


def _as_int(value: object, default: int) -> int:
    # Validate before the numeric fallback: UnicodeDecodeError is a ValueError.
    if isinstance(value, str):
        value = _scalar_text(value)
    try:
        return int(value)  # type: ignore[arg-type]
    except (TypeError, ValueError):
        return default


def _dedupe(values: list[str]) -> list[str]:
    seen: set[str] = set()
    out: list[str] = []
    for value in values:
        if value not in seen:
            seen.add(value)
            out.append(value)
    return out
