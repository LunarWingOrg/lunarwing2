"""Tests for reading a Hermes ``skills/`` tree into source IR."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from hermes_kawarimi.model import HermesAgentSnapshot
from hermes_kawarimi.skills_extract import extract_skills, parse_frontmatter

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


if __name__ == "__main__":
    unittest.main()
