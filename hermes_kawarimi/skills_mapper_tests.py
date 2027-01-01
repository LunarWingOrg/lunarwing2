"""Tests for translating Hermes skills into LunarWing ``MappedSkill`` rows."""

from __future__ import annotations

import json
import re
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from hermes_kawarimi import skills_mapper
from hermes_kawarimi.mapper import map_agent
from hermes_kawarimi.model import (
    SKILL_FILE_OVERSIZED,
    SKILL_FILE_UNREADABLE,
    HermesAgentSnapshot,
    HermesSkill,
    HermesSkillFile,
    MappedAgent,
)
from hermes_kawarimi.skills_extract import extract_skills
from hermes_kawarimi.skills_mapper import (
    MAX_KEYWORDS_PER_SKILL,
    MAX_TAGS_PER_SKILL,
    map_skill,
    map_skills,
)

try:
    import yaml
except ImportError:  # pragma: no cover - pyyaml ships in requirements.txt
    yaml = None  # type: ignore[assignment]


_UNSET = object()


def _skill(
    name: str | None = None,
    dir_name: str = "demo",
    frontmatter=_UNSET,
    body: str = "Body text.\n",
    source_rel: str = "demo",
    files: list | None = None,
) -> HermesSkill:
    if frontmatter is _UNSET:
        # Default to a minimal, valid frontmatter so tests exercise the
        # translation path rather than the "no frontmatter" path.
        frontmatter = {"name": name if name else dir_name}
    return HermesSkill(
        dir_name=dir_name,
        source_rel=source_rel,
        frontmatter=frontmatter,
        body=body,
        raw="",
        files=files or [],
    )


class NameTests(unittest.TestCase):
    def test_valid_name_preserved(self) -> None:
        row = map_skill(_skill(frontmatter={"name": "good-name"}))
        self.assertIsNotNone(row)
        self.assertEqual(row.name, "good-name")

    def test_invalid_name_falls_back_to_dir(self) -> None:
        row = map_skill(_skill(frontmatter={"name": "bad name!!"}, dir_name="good-dir"))
        self.assertIsNotNone(row)
        self.assertEqual(row.name, "good-dir")
        self.assertTrue(any("invalid name" in w for w in row.warnings))

    def test_directory_flatten_reported(self) -> None:
        row = map_skill(
            _skill(dir_name="volta-rp", source_rel="creative/volta-rp")
        )  # frontmatter name defaults to dir_name
        self.assertIsNotNone(row)
        self.assertEqual(row.name, "volta-rp")
        self.assertEqual(row.source_rel, "creative/volta-rp")
        self.assertTrue(any("flattened" in w for w in row.warnings))

    def test_name_collision_flagged(self) -> None:
        skills = [
            _skill(dir_name="dup", source_rel="a/dup"),
            _skill(dir_name="dup", source_rel="b/dup"),
        ]
        mapped, _ = map_skills(skills)
        self.assertEqual(len(mapped), 2)
        self.assertTrue(any("name collision" in w for w in mapped[1].warnings))


class BodyTests(unittest.TestCase):
    def test_empty_body_skipped(self) -> None:
        self.assertIsNone(map_skill(_skill(body="   \n")))

    def test_body_preserved(self) -> None:
        row = map_skill(_skill(body="# Heading\n\nContent here.\n"))
        self.assertIsNotNone(row)
        self.assertIn("Content here.", row.skill_md)


class ActivationTests(unittest.TestCase):
    def test_triggers_become_keywords(self) -> None:
        row = map_skill(_skill(frontmatter={"triggers": ["alpha", "beta"]}))
        self.assertIsNotNone(row)
        self.assertIn("alpha", row.keywords)
        self.assertIn("beta", row.keywords)

    def test_tags_preserved(self) -> None:
        row = map_skill(_skill(frontmatter={"tags": ["one", "two"]}))
        self.assertIsNotNone(row)
        self.assertIn("tags:", row.skill_md)
        self.assertIn("one", row.skill_md)

    def test_short_keywords_dropped(self) -> None:
        row = map_skill(_skill(frontmatter={"triggers": ["ab", "abcd"]}))
        self.assertIsNotNone(row)
        self.assertEqual(row.keywords, ["abcd"])
        self.assertTrue(any("too-short" in w for w in row.warnings))

    def test_keyword_cap_enforced(self) -> None:
        many = [f"keyword{i}" for i in range(40)]
        row = map_skill(_skill(frontmatter={"triggers": many}))
        self.assertIsNotNone(row)
        self.assertEqual(len(row.keywords), MAX_KEYWORDS_PER_SKILL)
        self.assertTrue(any("LunarWing cap" in w for w in row.warnings))

    def test_tag_cap_enforced(self) -> None:
        many = [f"tag{i}" for i in range(30)]
        row = map_skill(_skill(frontmatter={"tags": many}))
        self.assertIsNotNone(row)
        self.assertEqual(row.skill_md.count("- tag"), MAX_TAGS_PER_SKILL)

    def test_keywords_synthesized_when_absent(self) -> None:
        row = map_skill(
            _skill(
                dir_name="vision-fallback",
                frontmatter={"description": "Analyze images with vision models"},
            )
        )
        self.assertIsNotNone(row)
        self.assertTrue(row.keywords)
        self.assertTrue(any("synthesized" in w for w in row.warnings))

    def test_existing_activation_block_passthrough(self) -> None:
        row = map_skill(
            _skill(
                frontmatter={
                    "activation": {
                        "keywords": ["direct"],
                        "max_context_tokens": 1234,
                    }
                }
            )
        )
        self.assertIsNotNone(row)
        self.assertIn("direct", row.keywords)
        self.assertIn("max_context_tokens: 1234", row.skill_md)


class FrontmatterRenderTests(unittest.TestCase):
    def test_rendered_skill_md_is_parseable_shape(self) -> None:
        row = map_skill(
            _skill(
                frontmatter={
                    "name": "demo",
                    "version": "1.2.3",
                    "description": "A demo skill",
                    "triggers": ["demo"],
                }
            )
        )
        self.assertIsNotNone(row)
        md = row.skill_md
        self.assertTrue(md.startswith("---\n"))
        self.assertIn("name: demo", md)
        self.assertIn("version: 1.2.3", md)
        self.assertIn("description: A demo skill", md)
        self.assertIn("activation:", md)
        self.assertEqual(md.count("---"), 2)

    def test_hermes_only_keys_dropped(self) -> None:
        row = map_skill(
            _skill(
                frontmatter={
                    "name": "demo",
                    "author": "someone",
                    "license": "MIT",
                    "platforms": ["linux"],
                }
            )
        )
        self.assertIsNotNone(row)
        self.assertNotIn("author:", row.skill_md)
        self.assertNotIn("license:", row.skill_md)
        self.assertTrue(any("dropped Hermes-only keys" in w for w in row.warnings))

    def test_description_with_colon_is_quoted(self) -> None:
        row = map_skill(
            _skill(frontmatter={"name": "demo", "description": "Does: things"})
        )
        self.assertIsNotNone(row)
        self.assertIn('description: "Does: things"', row.skill_md)

    def test_requires_mapped_to_gating(self) -> None:
        row = map_skill(
            _skill(
                frontmatter={
                    "name": "demo",
                    "prerequisites": ["git", "docker"],
                }
            )
        )
        self.assertIsNotNone(row)
        self.assertIn("requires:", row.skill_md)
        self.assertIn("git", row.skill_md)


class SidecarTests(unittest.TestCase):
    def test_sidecars_carried_but_not_skill_md(self) -> None:
        skill = _skill(
            files=[
                HermesSkillFile(rel_path="SKILL.md", content="raw", size=3),
                HermesSkillFile(rel_path="scripts/x.py", content="pass", size=4),
            ]
        )
        row = map_skill(skill)
        self.assertIsNotNone(row)
        self.assertEqual(list(row.sidecars), ["scripts/x.py"])
        self.assertEqual(row.skipped_sidecars, {})

    def test_textless_sidecars_are_reported_not_silently_dropped(self) -> None:
        """An empty file, a binary asset and an oversized file are three
        different omissions; each must name itself and its reason."""
        skill = _skill(
            files=[
                HermesSkillFile(rel_path="SKILL.md", content="raw", size=3),
                HermesSkillFile(rel_path="assets/ok.txt", content="hi", size=2),
                HermesSkillFile(rel_path="assets/empty.txt", content="", size=0),
                HermesSkillFile(
                    rel_path="assets/logo.png",
                    content="",
                    size=99,
                    skipped_reason=SKILL_FILE_UNREADABLE,
                ),
                HermesSkillFile(
                    rel_path="assets/big.bin",
                    content="",
                    size=3 * 1024 * 1024,
                    skipped_reason=SKILL_FILE_OVERSIZED,
                ),
            ]
        )
        row = map_skill(skill)
        self.assertIsNotNone(row)
        self.assertEqual(list(row.sidecars), ["assets/ok.txt"])
        self.assertEqual(
            row.skipped_sidecars,
            {
                "assets/empty.txt": "empty (0 bytes)",
                "assets/logo.png": "unreadable (99 bytes)",
                "assets/big.bin": "oversized (3145728 bytes)",
            },
        )
        note = next(w for w in row.warnings if "sidecar file(s) not installed" in w)
        self.assertIn("3 sidecar file(s) not installed", note)
        for path in ("assets/empty.txt", "assets/logo.png", "assets/big.bin"):
            self.assertIn(path, note)
        self.assertIn("unreadable", note)

    def test_a_file_collected_without_a_reason_reads_as_empty(self) -> None:
        """Rows built before ``skipped_reason`` existed must not read as text."""
        row = map_skill(
            _skill(files=[HermesSkillFile(rel_path="assets/x.txt", content="", size=0)])
        )
        self.assertIsNotNone(row)
        self.assertEqual(row.skipped_sidecars, {"assets/x.txt": "empty (0 bytes)"})


class MappingListTests(unittest.TestCase):
    def test_skipped_skills_reported_as_warnings(self) -> None:
        skills = [
            _skill(dir_name="ok", body="Fine.\n"),
            _skill(dir_name="bad", body="  \n"),
        ]
        mapped, warnings = map_skills(skills)
        self.assertEqual(len(mapped), 1)
        self.assertTrue(
            any("empty prompt body" in w for w in warnings),
            f"expected an empty-body warning, got {warnings}",
        )


# --------------------------------------------------------------------------- #
# WI#1175 — emitted frontmatter must load back as the manifest we intended
# --------------------------------------------------------------------------- #

# Descriptions that used to emit an unquoted scalar that either ended the YAML
# document early (line break + ``---``) or failed to scan (leading indicator).
HOSTILE_DESCRIPTIONS = (
    "A plain description.",
    "harmless\r---",
    "harmless\x85---",
    "harmless\u2028---",
    "harmless\u2029---",
    "harmless\rtext",
    "- a helper for the release train",
    "? optional extra",
    ": colon first",
    ", comma first",
    "# hash first",
)

# The subset the legacy rule emitted *unquoted* — its class already covered
# ``:``/``,``/``#``, so those never broke. The round-trip assertion below only
# has teeth on the values the old rule let through.
LEGACY_BREAKING_DESCRIPTIONS = (
    "harmless\r---",
    "harmless\x85---",
    "harmless\u2028---",
    "harmless\u2029---",
    "harmless\rtext",
    "- a helper for the release train",
    "? optional extra",
)

# The pre-WI#1175 quoting rule, kept verbatim so the round-trip assertion below
# can prove it still fails when the fix is reverted.
_LEGACY_UNSAFE = re.compile(r"[:#\[\]{}&*!|>'\"%@`,\n\t]")


def _legacy_yaml_scalar(value: object) -> str:
    text = str(value)
    if text == "":
        return '""'
    if _LEGACY_UNSAFE.search(text) or text.strip() != text:
        return json.dumps(text, ensure_ascii=False)
    if text.lower() in ("true", "false", "null", "yes", "no", "on", "off", "~"):
        return json.dumps(text)
    return text


def _frontmatter_of(skill_md: str) -> str:
    """The YAML block between the opening and closing ``---`` delimiters."""
    match = re.match(r"---\n(.*?)\n---\n", skill_md, re.DOTALL)
    if match is None:
        raise AssertionError(f"no frontmatter block in {skill_md!r}")
    return match.group(1) + "\n"


def _hostile_skill(description: str) -> HermesSkill:
    """A skill whose emitted gating block must survive ``description``."""
    return _skill(
        frontmatter={
            "name": "demo",
            "version": "1.2.3",
            "description": description,
            "triggers": ["deploy"],
            "max_context_tokens": 800,
            "prerequisites": ["git"],
        }
    )


@unittest.skipIf(yaml is None, "pyyaml not installed")
class RoundTripTests(unittest.TestCase):
    """``yaml.safe_load`` of the emitted frontmatter == the intended manifest."""

    def _load(self, skill_md: str):
        try:
            return yaml.safe_load(_frontmatter_of(skill_md))
        except yaml.YAMLError:
            return None

    def _faithful(self, row, description: str) -> bool:
        """True when the emitted file loads with the description and gating."""
        data = self._load(row.skill_md)
        if not isinstance(data, dict) or data.get("description") != description:
            return False
        activation = data.get("activation")
        if not isinstance(activation, dict):
            return False
        if activation.get("keywords") != ["deploy"]:
            return False
        if activation.get("max_context_tokens") != 800:
            return False
        requires = (data.get("metadata") or {}).get("openclaw", {}).get("requires")
        return isinstance(requires, dict) and requires.get("bins") == ["git"]

    def test_hostile_descriptions_keep_activation_and_gating(self) -> None:
        for description in HOSTILE_DESCRIPTIONS:
            with self.subTest(description=description):
                row = map_skill(_hostile_skill(description))
                self.assertIsNotNone(row)
                self.assertTrue(
                    self._faithful(row, description),
                    f"gating lost for {description!r}: {row.skill_md!r}",
                )

    def test_legacy_quoting_breaks_the_round_trip(self) -> None:
        """Negative control: the assertion above has teeth."""
        for description in LEGACY_BREAKING_DESCRIPTIONS:
            with self.subTest(description=description):
                with mock.patch.object(
                    skills_mapper, "_yaml_scalar", _legacy_yaml_scalar
                ):
                    row = map_skill(_hostile_skill(description))
                self.assertFalse(
                    self._faithful(row, description),
                    f"legacy quoting unexpectedly round-tripped {description!r}",
                )

    def test_emitted_frontmatter_equals_intended_manifest(self) -> None:
        description = "Does: things \u2028 and \U0001F600 and \x85 breaks"
        row = map_skill(
            _skill(
                frontmatter={
                    "name": "demo",
                    "version": "1.2.3",
                    "description": description,
                    "triggers": ["- fast", "? help", "deploy"],
                    "tags": ["ops"],
                    "max_context_tokens": 800,
                    "metadata": {
                        "openclaw": {
                            "requires": {
                                "bins": ["git"],
                                "env": ["TOKEN"],
                                "config": ["/etc/demo.toml"],
                            }
                        }
                    },
                }
            )
        )
        self.assertIsNotNone(row)
        self.assertEqual(
            self._load(row.skill_md),
            {
                "name": "demo",
                "version": "1.2.3",
                "description": description,
                "activation": {
                    "keywords": ["- fast", "? help", "deploy"],
                    "tags": ["ops"],
                    "max_context_tokens": 800,
                },
                "metadata": {
                    "openclaw": {
                        "requires": {
                            "bins": ["git"],
                            "env": ["TOKEN"],
                            "config": ["/etc/demo.toml"],
                        }
                    }
                },
            },
        )

    def test_numeric_versions_stay_strings(self) -> None:
        for version in ("1.10", "1.0", "2024", "0x1f", "2024-01-01"):
            with self.subTest(version=version):
                row = map_skill(_skill(frontmatter={"name": "demo", "version": version}))
                loaded = self._load(row.skill_md)
                self.assertIsInstance(loaded["version"], str)
                self.assertEqual(loaded["version"], version)

    def test_indicator_keywords_stay_strings(self) -> None:
        row = map_skill(
            _skill(frontmatter={"name": "demo", "triggers": ["- fast", "? help"]})
        )
        keywords = self._load(row.skill_md)["activation"]["keywords"]
        self.assertEqual(keywords, ["- fast", "? help"])
        self.assertTrue(all(isinstance(k, str) for k in keywords))

    def test_registry_line_ending_normalization_keeps_gating(self) -> None:
        """The registry replaces CR with LF before parsing (registry.rs)."""
        row = map_skill(_hostile_skill("harmless\r---"))
        normalized = row.skill_md.replace("\r\n", "\n").replace("\r", "\n")
        data = self._load(normalized)
        self.assertIsInstance(data, dict)
        self.assertEqual(data["description"], "harmless\r---")
        self.assertEqual(data["activation"]["keywords"], ["deploy"])
        self.assertEqual(
            data["metadata"]["openclaw"]["requires"]["bins"], ["git"]
        )

    def test_no_raw_line_breaks_in_emitted_frontmatter(self) -> None:
        for description in HOSTILE_DESCRIPTIONS:
            with self.subTest(description=description):
                row = map_skill(_hostile_skill(description))
                block = _frontmatter_of(row.skill_md)
                for char in ("\r", "\x85", "\u2028", "\u2029", "\x7f"):
                    self.assertNotIn(char, block)


@unittest.skipIf(yaml is None, "pyyaml not installed")
class SourceUnicodeTests(unittest.TestCase):
    """Exercise YAML escapes on disk, through extraction and the import report."""

    def _map_files(self, sources: dict[str, str]) -> MappedAgent:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            for name, fields in sources.items():
                path = home / "skills" / name / "SKILL.md"
                path.parent.mkdir(parents=True)
                path.write_text(
                    f"---\nname: {name}\n{fields}\n---\n\nPrompt.\n", encoding="utf-8"
                )
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            return map_agent(snap)

    def test_surrogate_pair_matches_literal_and_yaml_code_point(self) -> None:
        for moon in (r"\ud83c\udf19", r"\U0001F319", "🌙"):
            with self.subTest(moon=moon):
                fields = rf"""version: '1.10'
description: "Moon {moon}"
triggers: ["deploy {moon}", "deploy \U0001F319"]
max_context_tokens: 800
metadata:
  openclaw:
    requires:
      bins: [git]
      config: ["path/{moon}"]"""
                mapped = self._map_files({"demo": fields})
                self.assertEqual(mapped.warnings, [])
                (row,) = mapped.skills
                self.assertEqual(row.warnings, [])
                self.assertEqual(row.keywords, ["deploy 🌙"])
                self.assertEqual(
                    yaml.safe_load(_frontmatter_of(row.skill_md)),
                    {
                        "name": "demo",
                        "version": "1.10",
                        "description": "Moon 🌙",
                        "activation": {
                            "keywords": ["deploy 🌙"],
                            "max_context_tokens": 800,
                        },
                        "metadata": {
                            "openclaw": {
                                "requires": {"bins": ["git"], "config": ["path/🌙"]},
                            },
                        },
                    },
                )
                self.assertEqual(row.skill_md.split("\n---\n", 1)[1], "\nPrompt.\n")

    def test_unpaired_surrogates_skip_only_the_affected_skills(self) -> None:
        bad = {
            "high": r'description: "Moon \uD800"',
            "low": r'version: "v\uDFFF"',
            "reversed": r'activation: {keywords: ["deploy \uDF19\uD83C"]}',
            "separated": r'metadata: {openclaw: {requires: {bins: ["git\uD83Cx\uDF19"]}}}',
            "short": r'tags: ["\uD800"]',
            "limit": r'max_context_tokens: "800\uD800"',
        }
        mapped = self._map_files({**bad, "valid": r'description: "Literal \\uD800"'})
        self.assertEqual([row.name for row in mapped.skills], ["valid"])
        self.assertEqual(
            yaml.safe_load(_frontmatter_of(mapped.skills[0].skill_md))["description"],
            r"Literal \uD800",
        )
        for name in bad:
            with self.subTest(name=name):
                self.assertTrue(
                    any(
                        w.startswith(f"{name}:") and "surrogate" in w and "skipped" in w
                        for w in mapped.warnings
                    ),
                    mapped.warnings,
                )

    def test_synthesis_uses_character_thresholds_not_activation_bytes(self) -> None:
        description = "description: 我是 我们 你们 他们 这个 一个 就是 可以 没有"
        for name in ("demo", "demo-非"):
            with self.subTest(name=name):
                (row,) = self._map_files({name: description}).skills
                self.assertEqual(row.keywords, ["demo"])
                activation = yaml.safe_load(_frontmatter_of(row.skill_md))["activation"]
                self.assertEqual(activation["keywords"], ["demo"])

    def test_synthesis_breaks_length_ties_in_source_order_at_the_cap(self) -> None:
        words = "zebra tiger whale tiger raven otter horse camel eagle gecko elephant"
        (row,) = self._map_files({"demo": f"description: {words}"}).skills
        self.assertEqual(
            row.keywords,
            ["demo", "elephant", "zebra", "tiger", "whale", "raven", "otter", "horse", "camel"],
        )


# --------------------------------------------------------------------------- #
# WI#1178 — minimum length is counted in UTF-8 bytes, like the consumer
# --------------------------------------------------------------------------- #

# The count the mapper used to apply: Python characters. Kept verbatim so the
# negative control below can prove the assertions still have teeth.
def _legacy_len(value: str) -> int:
    return len(value)


@unittest.skipIf(yaml is None, "pyyaml not installed")
class ActivationLengthUnitTests(unittest.TestCase):
    """Entries LunarWing's byte-based ``enforce_limits`` keeps must survive."""

    def _activation(self, frontmatter: dict) -> dict:
        row = map_skill(_skill(frontmatter=frontmatter))
        self.assertIsNotNone(row)
        return yaml.safe_load(_frontmatter_of(row.skill_md))["activation"]

    @staticmethod
    def _entries(activation: dict, field: str) -> list:
        """Empty fields are not emitted at all, so a missing key means empty."""
        return activation.get(field) or []

    def test_short_unicode_veto_survives_mapping(self) -> None:
        """Two CJK characters are six UTF-8 bytes — LunarWing keeps the veto."""
        activation = self._activation(
            {
                "name": "demo",
                "triggers": ["deploy"],
                "activation": {
                    "keywords": ["deploy"],
                    "exclude_keywords": ["禁止"],
                    "tags": ["禁止"],
                },
            }
        )
        self.assertEqual(activation["exclude_keywords"], ["禁止"])
        self.assertEqual(activation["tags"], ["禁止"])

    def test_every_eligible_entry_survives_in_all_three_fields(self) -> None:
        for entry in ("禁止", "非", "🌙", "A🌙", "éé"):
            with self.subTest(entry=entry):
                activation = self._activation(
                    {
                        "name": "demo",
                        "activation": {
                            "keywords": [entry],
                            "exclude_keywords": [entry],
                            "tags": [entry],
                        },
                    }
                )
                self.assertEqual(activation["keywords"], [entry])
                self.assertEqual(activation["exclude_keywords"], [entry])
                self.assertEqual(activation["tags"], [entry])

    def test_two_byte_and_three_byte_controls_still_dropped(self) -> None:
        """``ab`` (2 bytes) and ``ø`` (2 bytes) stay below the limit; ``abc`` is 3."""
        row = map_skill(
            _skill(
                frontmatter={
                    "name": "demo",
                    "activation": {
                        "keywords": ["deploy"],
                        "exclude_keywords": ["ab", "ø", "abc"],
                        "tags": ["ab", "ø"],
                    },
                }
            )
        )
        activation = yaml.safe_load(_frontmatter_of(row.skill_md))["activation"]
        self.assertEqual(activation["exclude_keywords"], ["abc"])
        self.assertEqual(self._entries(activation, "tags"), [])
        for field in ("exclude_keywords", "tags"):
            self.assertTrue(
                any(
                    w.startswith(f"{field}:") and "too-short" in w
                    for w in row.warnings
                ),
                row.warnings,
            )

    def test_dropped_tags_are_now_reported(self) -> None:
        """The guide promises every loss is reported; tags used to vanish silently."""
        row = map_skill(_skill(frontmatter={"name": "demo", "tags": ["ab"]}))
        self.assertTrue(
            any(w.startswith("tags:") and "too-short" in w for w in row.warnings),
            row.warnings,
        )

    def test_byte_length_regression_is_the_negative_control(self) -> None:
        """Counting characters again drops the veto — the fix is load-bearing."""
        with mock.patch.object(skills_mapper, "_utf8_len", _legacy_len):
            activation = self._activation(
                {
                    "name": "demo",
                    "activation": {
                        "keywords": ["deploy"],
                        "exclude_keywords": ["禁止"],
                        "tags": ["禁止"],
                    },
                }
            )
        self.assertEqual(self._entries(activation, "exclude_keywords"), [])
        self.assertEqual(self._entries(activation, "tags"), [])

    def test_caps_still_enforced_on_eligible_entries(self) -> None:
        many = [f"kw{i:03d}" for i in range(40)]
        row = map_skill(
            _skill(
                frontmatter={
                    "name": "demo",
                    "activation": {
                        "keywords": many,
                        "exclude_keywords": many,
                        "tags": many,
                    },
                }
            )
        )
        activation = yaml.safe_load(_frontmatter_of(row.skill_md))["activation"]
        self.assertEqual(len(activation["keywords"]), MAX_KEYWORDS_PER_SKILL)
        self.assertEqual(len(activation["exclude_keywords"]), MAX_KEYWORDS_PER_SKILL)
        self.assertEqual(len(activation["tags"]), MAX_TAGS_PER_SKILL)


@unittest.skipIf(yaml is None, "pyyaml not installed")
class DiskBackedVetoTests(unittest.TestCase):
    """End-to-end: disk -> extract_skills -> map_agent -> typed-parser shape."""

    def _map(self, fields: str) -> MappedAgent:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            path = home / "skills" / "demo" / "SKILL.md"
            path.parent.mkdir(parents=True)
            path.write_text(
                f"---\nname: demo\n{fields}\n---\n\nPrompt.\n", encoding="utf-8"
            )
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            return map_agent(snap)

    def _activation(self, fields: str) -> dict:
        mapped = self._map(fields)
        (row,) = mapped.skills
        return yaml.safe_load(_frontmatter_of(row.skill_md))["activation"]

    def test_veto_survives_for_literal_and_escaped_unicode(self) -> None:
        """``禁止`` must still veto ``deploy 禁止`` after mapping."""
        for entry in ("禁止", r"\u7981\u6b62", r"\U00007981\U00006B62"):
            with self.subTest(entry=entry):
                activation = self._activation(
                    "description: deploy\n"
                    "activation:\n"
                    "  keywords: [deploy]\n"
                    f'  exclude_keywords: ["{entry}"]\n'
                    f'  tags: ["{entry}"]'
                )
                self.assertEqual(activation["exclude_keywords"], ["禁止"])
                self.assertEqual(activation["tags"], ["禁止"])

    def test_surrogate_pair_veto_is_normalized_before_measuring(self) -> None:
        activation = self._activation(
            "description: deploy\n"
            "activation:\n"
            "  keywords: [deploy]\n"
            r'  exclude_keywords: ["\ud83c\udf19"]'
        )
        self.assertEqual(activation["exclude_keywords"], ["🌙"])

    def test_mapped_veto_matches_literal_boundaries(self) -> None:
        for source, expected, vetoed, allowed in (
            ("禁止", "禁止", "deploy 禁止", "deploy"),
            ("非 ", "非 ", "deploy 非 prod", "deploy 非常"),
            (r"\u975e\u0020", "非 ", "deploy 非 prod", "deploy 非常"),
            (" é", " é", "deploy é", "deploy café"),
            (r"\u3000", "\u3000", "deploy\u3000abc", "deploy abc"),
        ):
            for nested in (False, True):
                with self.subTest(source=source, nested=nested):
                    fields = f'keywords: [deploy]\nexclude_keywords: ["{source}"]'
                    if nested:
                        fields = "activation:\n  " + fields.replace("\n", "\n  ")
                    activation = self._activation(fields)
                    self.assertEqual(activation["keywords"], ["deploy"])
                    self.assertEqual(activation["exclude_keywords"], [expected])
                    # Both messages match the exact keyword (10); only a
                    # literal exclusion substring should veto it (0).
                    for message, score in ((vetoed, 0), (allowed, 10)):
                        veto = any(
                            word.lower() in message.lower()
                            for word in activation["exclude_keywords"]
                        )
                        self.assertEqual(0 if veto else 10, score, message)

    def test_activation_whitespace_is_counted_before_filtering(self) -> None:
        for key in ("keywords", "trigger", "triggers", "activation"):
            with self.subTest(key=key):
                entries = r'[" é", "非 ", "\u3000", "  ", ""]'
                if key == "activation":
                    fields = f"activation:\n  keywords: {entries}\n  tags: {entries}"
                else:
                    fields = f"{key}: {entries}\ntags: {entries}"
                (row,) = self._map(fields).skills
                activation = yaml.safe_load(_frontmatter_of(row.skill_md))["activation"]
                for field in ("keywords", "tags"):
                    self.assertEqual(activation[field], [" é", "非 ", "\u3000"])
                    self.assertTrue(
                        any(
                            w.startswith(f"{field}: dropped too-short entries ['  ', '']")
                            for w in row.warnings
                        ),
                        row.warnings,
                    )

    def test_literal_trigger_does_not_change_pattern_or_prerequisite_trimming(self) -> None:
        (row,) = self._map(
            'trigger: " run "\npatterns: [" ^run ", " "]\nprerequisites: [" git ", " "]'
        ).skills
        manifest = yaml.safe_load(_frontmatter_of(row.skill_md))
        self.assertEqual(manifest["activation"]["keywords"], [" run "])
        self.assertEqual(manifest["activation"]["patterns"], ["^run"])
        self.assertEqual(manifest["metadata"]["openclaw"]["requires"]["bins"], ["git"])


# --------------------------------------------------------------------------- #
# WI#1180 — the source file, not the already-parsed mapping, is the oracle
# --------------------------------------------------------------------------- #


@unittest.skipIf(yaml is None, "pyyaml not installed")
class SourceRoundTripTests(unittest.TestCase):
    """Read a real SKILL.md off disk and map it, end to end.

    Crucible's Run 738 note on WI#1180: a mapping handed straight to
    ``map_skill`` is already past the point where ``yaml.safe_load`` rewrote
    ``version: 1.10`` into the float ``1.1``, so these tests must start from
    the file text. These checks read the emitted manifest back with PyYAML.
    """

    def _map_source(self, fields: str):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "skills" / "demo" / "SKILL.md"
            path.parent.mkdir(parents=True)
            path.write_text(
                f"---\nname: demo\ndescription: A demo skill\n"
                f"triggers: [deploy]\n{fields}\n---\n\nPrompt.\n",
                encoding="utf-8",
            )
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(Path(tmp), snap)
            return map_agent(snap).skills[0]

    def test_unquoted_numeric_version_round_trips_from_disk(self) -> None:
        row = self._map_source("version: 1.10")
        self.assertEqual(row.warnings, [])
        self.assertEqual(
            yaml.safe_load(_frontmatter_of(row.skill_md))["version"], "1.10"
        )

    def test_numeric_budget_and_text_version_round_trip_together(self) -> None:
        for literal, expected in (("0x40", 64), ("0b1000000", 64), ("0x1000", 4096)):
            for template in ("max_context_tokens: %s", "activation: {keywords: [deploy], max_context_tokens: %s}"):
                with self.subTest(literal=literal, template=template):
                    def mapped(value):
                        row = self._map_source("version: 1.10\n" + template % value)
                        return yaml.safe_load(_frontmatter_of(row.skill_md))

                    manifest = mapped(literal)
                    self.assertEqual(manifest["version"], "1.10")
                    self.assertEqual(manifest["activation"]["max_context_tokens"], expected)
                    self.assertEqual(manifest, mapped(expected))

    def test_merged_fields_and_explicit_siblings_keep_source_text(self) -> None:
        row = self._map_source(
            "<<: {version: 1.10, max_context_tokens: 0x40}\n"
            "metadata: {openclaw: {requires: {<<: {config: [off], env: [ENV]}, bins: [ON, 0010]}}}"
        )
        manifest = yaml.safe_load(_frontmatter_of(row.skill_md))
        self.assertEqual(manifest["version"], "1.10")
        self.assertEqual(manifest["activation"]["max_context_tokens"], 64)
        self.assertEqual(manifest["metadata"]["openclaw"]["requires"], {
            "config": ["off"], "env": ["ENV"], "bins": ["ON", "0010"]
        })

    def test_quoted_and_dotted_versions_are_unchanged(self) -> None:
        for source, expected in (
            ("version: '1.10'", "1.10"),
            ('version: "1.10"', "1.10"),
            ("version: 1.2.3", "1.2.3"),
            ("version: 2024", "2024"),
            ("version: 0", "0"),
        ):
            with self.subTest(source=source):
                row = self._map_source(source)
                self.assertEqual(row.warnings, [])
                self.assertEqual(
                    yaml.safe_load(_frontmatter_of(row.skill_md))["version"], expected
                )

    def test_unquoted_version_without_the_fix(self) -> None:
        """Negative control: the assertion above has teeth.

        ``map_skill`` on the mapping ``safe_load`` produces is exactly what the
        importer did before WI#1180 — the damage happens upstream of the
        writer, so quoting on the write side alone cannot repair it.
        """
        row = map_skill(_skill(frontmatter={"name": "demo", "version": 1.10}))
        self.assertEqual(
            yaml.safe_load(_frontmatter_of(row.skill_md))["version"], "1.1"
        )

    def test_prerequisite_bins_keep_source_text(self) -> None:
        """``ON``/``OFF``/``0010`` must not become ``True``/``False``/``8``."""
        row = self._map_source("version: 1.10\nprerequisites: [ON, OFF, 0010]")
        requires = yaml.safe_load(_frontmatter_of(row.skill_md))["metadata"][
            "openclaw"
        ]["requires"]
        self.assertEqual(requires["bins"], ["ON", "OFF", "0010"])

    def test_nested_requires_keep_source_text(self) -> None:
        row = self._map_source(
            "metadata:\n"
            "  openclaw:\n"
            "    requires:\n"
            "      bins: [git, 010]\n"
            "      config: [off]"
        )
        requires = yaml.safe_load(_frontmatter_of(row.skill_md))["metadata"][
            "openclaw"
        ]["requires"]
        self.assertEqual(requires, {"bins": ["git", "010"], "config": ["off"]})

    def test_null_prerequisite_keeps_its_source_text(self) -> None:
        """Run 738: ``[null]`` used to drop the whole gating block."""
        row = self._map_source("prerequisites: [null]")
        requires = yaml.safe_load(_frontmatter_of(row.skill_md))["metadata"][
            "openclaw"
        ]["requires"]
        self.assertEqual(requires["bins"], ["null"])


class YamlScalarTests(unittest.TestCase):
    def test_safe_values_stay_readable(self) -> None:
        for text in ("1.2.3", "deploy", "A plain description.", "v1.2", "0.0.1"):
            with self.subTest(text=text):
                self.assertEqual(skills_mapper._yaml_scalar(text), text)

    def test_unsafe_values_are_quoted(self) -> None:
        unsafe = (
            "- x", "? x", ": x", ", x", "# x", "1.10", "2024", "1.0", "0x1f",
            "true", "null", "2024-01-01", " lead", "trail ", "a b\nc",
        )
        for text in unsafe:
            with self.subTest(text=text):
                rendered = skills_mapper._yaml_scalar(text)
                self.assertTrue(
                    rendered.startswith('"') and rendered.endswith('"'), rendered
                )

    def test_line_break_characters_are_escaped(self) -> None:
        for char in ("\r", "\x85", "\u2028", "\u2029", "\x7f", "\x80"):
            with self.subTest(char=char):
                rendered = skills_mapper._yaml_scalar(f"harmless{char}---")
                self.assertNotIn(char, rendered)

    def test_empty_value_renders_as_empty_string(self) -> None:
        self.assertEqual(skills_mapper._yaml_scalar(""), '""')


if __name__ == "__main__":
    unittest.main()
