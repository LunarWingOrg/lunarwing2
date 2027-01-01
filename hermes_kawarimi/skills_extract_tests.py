"""Tests for reading a Hermes ``skills/`` tree into source IR."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from hermes_kawarimi.model import (
    SKILL_FILE_EMPTY,
    SKILL_FILE_OVERSIZED,
    SKILL_FILE_UNREADABLE,
    HermesAgentSnapshot,
)
from hermes_kawarimi.skills_extract import MAX_FILE_BYTES, extract_skills, parse_frontmatter

SKILL_TEMPLATE = """---
name: {name}
description: {description}
---

# {name}

Body text.
"""


def _write_skill(root: Path, rel: str, name: str, description: str = "Does a thing") -> Path:
    d = root / rel
    d.mkdir(parents=True, exist_ok=True)
    (d / "SKILL.md").write_text(
        SKILL_TEMPLATE.format(name=name, description=description), encoding="utf-8"
    )
    return d


class SkillsExtractTests(unittest.TestCase):
    def test_flat_skill_discovered(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            _write_skill(home / "skills", "solo", "solo")
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            self.assertEqual([s.dir_name for s in snap.skills], ["solo"])
            self.assertEqual(snap.skills[0].source_rel, "solo")

    def test_categorised_skill_records_source_rel(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            _write_skill(home / "skills", "creative/volta-rp", "volta-rp")
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            self.assertEqual(len(snap.skills), 1)
            self.assertEqual(snap.skills[0].source_rel, "creative/volta-rp")
            self.assertEqual(snap.skills[0].dir_name, "volta-rp")

    def test_sidecars_collected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            d = _write_skill(home / "skills", "cat/tool", "tool")
            (d / "scripts").mkdir()
            (d / "scripts" / "run.py").write_text("print('hi')", encoding="utf-8")
            (d / "references").mkdir()
            (d / "references" / "api.md").write_text("# API", encoding="utf-8")
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            skill = snap.skills[0]
            self.assertEqual(skill.sidecar_count, 2)
            self.assertTrue(skill.has_scripts)
            paths = {f.rel_path for f in skill.files}
            self.assertIn("scripts/run.py", paths)
            self.assertIn("references/api.md", paths)

    def test_textless_files_record_why_they_have_no_text(self) -> None:
        """Empty, binary and oversized are distinct omissions, not one "empty"."""
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            d = _write_skill(home / "skills", "tool", "tool")
            (d / "assets").mkdir()
            (d / "assets" / "ok.txt").write_text("text", encoding="utf-8")
            (d / "assets" / "empty.txt").write_bytes(b"")
            (d / "assets" / "logo.png").write_bytes(b"\x89PNG\r\n\x1a\n\xff\xfe\x00")
            (d / "assets" / "big.bin").write_bytes(b"x" * (MAX_FILE_BYTES + 1))
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            reasons = {f.rel_path: f.skipped_reason for f in snap.skills[0].files}
            self.assertEqual(reasons["assets/ok.txt"], "")
            self.assertEqual(reasons["assets/empty.txt"], SKILL_FILE_EMPTY)
            self.assertEqual(reasons["assets/logo.png"], SKILL_FILE_UNREADABLE)
            self.assertEqual(reasons["assets/big.bin"], SKILL_FILE_OVERSIZED)

    def test_archived_dir_skipped_by_default(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            _write_skill(home / "skills", ".archive/old", "old")
            _write_skill(home / "skills", "live", "live")
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            self.assertEqual([s.dir_name for s in snap.skills], ["live"])
            self.assertTrue(
                any(".archive" in w for w in snap.warnings),
                "expected a warning about the skipped archive",
            )

    def test_archived_dir_included_when_asked(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            _write_skill(home / "skills", ".archive/old", "old")
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap, include_archived=True)
            self.assertEqual([s.dir_name for s in snap.skills], ["old"])

    def test_symlink_skipped(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            real = _write_skill(home / "elsewhere", "linked", "linked")
            skills = home / "skills"
            skills.mkdir()
            (skills / "linked").symlink_to(real)
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            self.assertEqual(snap.skills, [])
            self.assertTrue(any("symlink" in w for w in snap.warnings))

    def test_missing_skills_dir_is_not_an_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(Path(tmp), snap)
            self.assertEqual(snap.skills, [])
            self.assertEqual(snap.warnings, [])

    def test_too_deep_nesting_warned(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            _write_skill(home / "skills", "cat/sub/deep", "deep")
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            self.assertEqual(snap.skills, [])
            self.assertTrue(
                any("too deep" in w for w in snap.warnings),
                f"expected a too-deep warning, got {snap.warnings}",
            )

    def test_empty_body_warned(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            d = home / "skills" / "empty"
            d.mkdir(parents=True)
            (d / "SKILL.md").write_text("---\nname: empty\n---\n", encoding="utf-8")
            snap = HermesAgentSnapshot(source_path=tmp)
            extract_skills(home, snap)
            self.assertTrue(any("empty prompt body" in w for w in snap.skills[0].warnings))


class FrontmatterTests(unittest.TestCase):
    def test_parses_mapping_and_body(self) -> None:
        fm, body, warn = parse_frontmatter("---\nname: x\ndescription: y\n---\n\nHello\n")
        self.assertIsNone(warn)
        self.assertEqual(fm, {"name": "x", "description": "y"})
        self.assertEqual(body.strip(), "Hello")

    def test_no_frontmatter(self) -> None:
        fm, body, warn = parse_frontmatter("# Just markdown\n")
        self.assertIsNone(fm)
        self.assertIn("no YAML frontmatter", warn or "")
        self.assertEqual(body, "# Just markdown\n")

    def test_unterminated_frontmatter(self) -> None:
        fm, _, warn = parse_frontmatter("---\nname: x\n\nBody\n")
        self.assertIsNone(fm)
        self.assertIn("unterminated", warn or "")

    def test_bom_stripped(self) -> None:
        fm, _, warn = parse_frontmatter("\ufeff---\nname: x\n---\nBody\n")
        self.assertIsNone(warn)
        self.assertEqual(fm, {"name": "x"})

    def test_unquoted_numeric_scalar_keeps_its_source_text(self) -> None:
        """``safe_load`` resolves ``1.10`` to the float ``1.1`` (WI#1180)."""
        fm, _, warn = parse_frontmatter("---\nversion: 1.10\n---\nBody\n")
        self.assertIsNone(warn)
        self.assertEqual(fm, {"version": "1.10"})

    def test_every_yaml_1_1_resolution_keeps_its_source_text(self) -> None:
        scalars = {
            "1.10": "1.10",  # float, trailing zero
            "1.0": "1.0",  # float
            "2024": "2024",  # int
            "0x1f": "0x1f",  # hex int
            "0010": "0010",  # octal int
            "2024-01-01": "2024-01-01",  # timestamp
            "ON": "ON",  # bool
            "off": "off",  # bool
            "null": "null",  # null
            "~": "~",  # null
        }
        for scalar, expected in scalars.items():
            with self.subTest(scalar=scalar):
                fm, _, warn = parse_frontmatter(f"---\nv: {scalar}\n---\nBody\n")
                self.assertIsNone(warn)
                self.assertEqual(fm, {"v": expected})

    def test_quoted_and_dotted_scalars_are_unchanged(self) -> None:
        for scalar, expected in (
            ("'1.10'", "1.10"),
            ('"1.10"', "1.10"),
            ("1.2.3", "1.2.3"),
            ("!!str 1.10", "1.10"),
            ("plain", "plain"),
        ):
            with self.subTest(scalar=scalar):
                fm, _, warn = parse_frontmatter(f"---\nv: {scalar}\n---\nBody\n")
                self.assertIsNone(warn)
                self.assertEqual(fm, {"v": expected})

    def test_sequence_and_nested_mapping_keep_source_text(self) -> None:
        fm, _, warn = parse_frontmatter(
            "---\n"
            "prerequisites: [ON, OFF, 0010]\n"
            "metadata:\n"
            "  openclaw:\n"
            "    requires:\n"
            "      bins: [git, 010]\n"
            "---\nBody\n"
        )
        self.assertIsNone(warn)
        self.assertEqual(fm["prerequisites"], ["ON", "OFF", "0010"])
        self.assertEqual(
            fm["metadata"]["openclaw"]["requires"], {"bins": ["git", "010"]}
        )

    def test_empty_value_stays_absent(self) -> None:
        fm, _, warn = parse_frontmatter("---\nv:\n---\nBody\n")
        self.assertIsNone(warn)
        self.assertEqual(fm, {"v": None})

    def test_escapes_are_not_decoded_twice(self) -> None:
        fm, _, warn = parse_frontmatter('---\nv: "Moon \\ud83c\\udf19"\n---\nBody\n')
        self.assertIsNone(warn)
        self.assertEqual(fm, {"v": "Moon \ud83c\udf19"})

    def test_merge_keys_keep_safe_load_structure(self) -> None:
        fm, _, warn = parse_frontmatter(
            "---\nbase: &b {x: 1}\nd: {<<: *b, y: 2}\n---\nBody\n"
        )
        self.assertIsNone(warn)
        self.assertEqual(fm["d"], {"x": "1", "y": "2"})

    def test_structure_errors_still_reported(self) -> None:
        for text, needle in (
            ("---\n- a\n- b\n---\nBody\n", "not a mapping"),
            ("---\nv: [1, 2\n---\nBody\n", "invalid YAML"),
        ):
            with self.subTest(needle=needle):
                fm, _, warn = parse_frontmatter(text)
                self.assertIsNone(fm)
                self.assertIn(needle, warn or "")


if __name__ == "__main__":
    unittest.main()
