"""Tests for translating Hermes skills into LunarWing ``MappedSkill`` rows."""

from __future__ import annotations

import unittest

from hermes_kawarimi.model import HermesSkill, HermesSkillFile
from hermes_kawarimi.skills_mapper import (
    MAX_KEYWORDS_PER_SKILL,
    MAX_TAGS_PER_SKILL,
    map_skill,
    map_skills,
)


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


if __name__ == "__main__":
    unittest.main()
