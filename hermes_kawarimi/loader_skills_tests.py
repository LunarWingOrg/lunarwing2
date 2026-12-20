"""Unit tests for the loader's skill-install and verification path.

No root, no tenant, no DB: ``install_skills`` is patched out where the write
itself is irrelevant, and the verification is exercised against real files in a
temp directory where it is not.
"""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from hermes_kawarimi import loader
from hermes_kawarimi.loader import (
    ImportResult,
    _install_skills,
    _probe_messages,
    _skills_dir,
    _verify_installed_skill,
)
from hermes_kawarimi.model import MappedAgent, MappedSkill
from hermes_kawarimi.skills_install import SkillInstallError, source_manifest


def _skill(
    name: str = "demo",
    source_rel: str = "demo",
    skill_md: str | None = None,
    source_frontmatter: dict | None = None,
) -> MappedSkill:
    if skill_md is None:
        skill_md = (
            "---\nname: demo\nversion: 1.2.3\ndescription: deploy helper\n"
            "activation:\n  keywords:\n    - deploy\n  max_context_tokens: 2000\n"
            "---\n\nPrompt.\n"
        )
    if source_frontmatter is None:
        # A nested ``activation`` block is passed through by the mapper, so the
        # source has to declare its keywords there (flat ``triggers`` would be
        # ignored alongside it).
        source_frontmatter = {
            "name": "demo",
            "version": "1.2.3",
            "description": "deploy helper",
            "activation": {"keywords": ["deploy"], "max_context_tokens": 2000},
        }
    return MappedSkill(
        name=name,
        source_rel=source_rel,
        skill_md=skill_md,
        source_frontmatter=source_frontmatter,
    )


class SkillsDirTest(unittest.TestCase):
    def test_explicit_skills_dir_wins(self) -> None:
        self.assertEqual(
            _skills_dir({"SKILLS_DIR": "/srv/skills", "LUNARWING_BASE_DIR": "/base"}, None),
            Path("/srv/skills"),
        )

    def test_base_dir_fallback(self) -> None:
        self.assertEqual(
            _skills_dir({"LUNARWING_BASE_DIR": "/base"}, None), Path("/base/skills")
        )

    def test_tenant_default_when_env_is_empty(self) -> None:
        class _Plan:
            tenant = "acme"

        self.assertEqual(
            _skills_dir({}, _Plan()), Path("/home/acme/lunarwing/state/skills")
        )


class ProbeMessagesTest(unittest.TestCase):
    def test_positive_and_negative_probes(self) -> None:
        probes = _probe_messages(
            {"activation": {"keywords": ["deploy"], "exclude_keywords": ["prod"]}}
        )
        self.assertEqual(probes, [("please use deploy now", True), ("please use deploy prod", False)])

    def test_positive_probe_avoids_a_keyword_containing_an_exclusion(self) -> None:
        # keywords[0] contains the exclusion, so using it would make the
        # must-select probe fail for a reason unrelated to the import.
        probes = _probe_messages(
            {
                "activation": {
                    "keywords": ["deployprod", "ship"],
                    "exclude_keywords": ["prod"],
                }
            }
        )
        self.assertEqual(probes[0], ("please use ship now", True))

    def test_no_keywords_yields_no_positive_probe(self) -> None:
        probes = _probe_messages({"activation": {"exclude_keywords": ["prod"]}})
        self.assertEqual(probes, [("please use it prod", False)])

    def test_no_exclusions_yields_no_veto_probe(self) -> None:
        probes = _probe_messages({"activation": {"keywords": ["deploy"]}})
        self.assertEqual(probes, [("please use deploy now", True)])


class VerifyInstalledSkillTest(unittest.TestCase):
    def _write(self, root: Path, skill_md: str) -> str:
        dest = root / "demo"
        dest.mkdir(parents=True, exist_ok=True)
        (dest / "SKILL.md").write_text(skill_md, encoding="utf-8")
        return str(dest)

    def test_faithful_install_reports_no_differences(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = self._write(Path(tmp), _skill().skill_md)
            mapped = MappedAgent(skills=[_skill()])
            result = ImportResult()
            _verify_installed_skill("demo", path, mapped, result)
            self.assertEqual(result.skill_checks[0]["field_differences"], [])
            self.assertTrue(all(c["ok"] for c in result.skill_checks[0]["checks"]))
            self.assertEqual(result.warnings, [])

    def test_lost_veto_is_reported_as_a_selection_difference(self) -> None:
        # The source excludes "禁止"; the installed file dropped it, so the
        # veto probe scores 10 where the source scored 0.
        source = _skill(
            source_frontmatter={
                "name": "demo",
                "activation": {"keywords": ["deploy"], "exclude_keywords": ["禁止"]},
            }
        )
        with tempfile.TemporaryDirectory() as tmp:
            path = self._write(Path(tmp), _skill().skill_md)
            result = ImportResult()
            _verify_installed_skill("demo", path, MappedAgent(skills=[source]), result)
            veto = [c for c in result.skill_checks[0]["checks"] if not c["expect_match"]]
            self.assertEqual(veto[0]["source_score"], 0)
            self.assertEqual(veto[0]["installed_score"], 10)
            self.assertFalse(veto[0]["ok"])
            self.assertTrue(any("selection differs" in w for w in result.warnings))

    def test_changed_version_is_reported_as_a_field_difference(self) -> None:
        source = _skill(
            source_frontmatter={
                "name": "demo",
                "version": "1.10",
                "description": "deploy helper",
                "activation": {"keywords": ["deploy"]},
            }
        )
        with tempfile.TemporaryDirectory() as tmp:
            path = self._write(Path(tmp), _skill().skill_md)  # writes version 1.2.3
            result = ImportResult()
            _verify_installed_skill("demo", path, MappedAgent(skills=[source]), result)
            self.assertIn(
                "version: source '1.10' != installed '1.2.3'",
                result.skill_checks[0]["field_differences"],
            )
            self.assertTrue(any("field differs" in w for w in result.warnings))

    def test_missing_source_frontmatter_is_reported_not_assumed(self) -> None:
        skill = _skill()
        skill.source_frontmatter = None
        with tempfile.TemporaryDirectory() as tmp:
            path = self._write(Path(tmp), skill.skill_md)
            result = ImportResult()
            _verify_installed_skill("demo", path, MappedAgent(skills=[skill]), result)
            self.assertEqual(result.skill_checks, [])
            self.assertTrue(any("no original Hermes frontmatter" in w for w in result.warnings))

    def test_unreadable_installed_file_is_a_warning(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            result = ImportResult()
            _verify_installed_skill("demo", str(Path(tmp) / "missing"), MappedAgent(skills=[_skill()]), result)
            self.assertEqual(result.skill_checks, [])
            self.assertTrue(any("could not re-read" in w for w in result.warnings))


class InstallSkillsWiringTest(unittest.TestCase):
    def test_no_skills_is_a_no_op(self) -> None:
        result = ImportResult()
        _install_skills({}, None, MappedAgent(), result)
        self.assertEqual(result.counts, {})

    def test_install_error_becomes_a_warning_not_a_failure(self) -> None:
        class _Plan:
            tenant = "acme"

        mapped = MappedAgent(skills=[_skill()])

        def _boom(*_args, **_kwargs):
            raise SkillInstallError("skills dir is a symlink")

        original = loader.install_skills
        loader.install_skills = _boom
        try:
            result = ImportResult()
            _install_skills({"SKILLS_DIR": "/tmp/x"}, _Plan(), mapped, result)
        finally:
            loader.install_skills = original
        self.assertTrue(any("skills not installed" in w for w in result.warnings))

    def test_counts_and_rejections_are_recorded(self) -> None:
        class _Plan:
            tenant = "acme"

        class _Installed:
            name = "demo"
            path = "/tmp/x/demo"
            files_written = 2

        class _Report:
            installed = [_Installed()]
            rejected = ["collision on skills/other/"]
            warnings = ["note"]

        original = loader.install_skills
        loader.install_skills = lambda *_a, **_k: _Report()
        try:
            result = ImportResult()
            mapped = MappedAgent(skills=[_skill()])
            # No source_frontmatter on the fake path: verification must warn
            # rather than compare the mapped text against itself.
            mapped.skills[0].source_frontmatter = None
            _install_skills({"SKILLS_DIR": "/tmp/x"}, _Plan(), mapped, result)
        finally:
            loader.install_skills = original

        self.assertEqual(result.counts["skills"], 1)
        self.assertEqual(result.counts["skill_files"], 2)
        self.assertTrue(any("skill not installed" in w for w in result.warnings))
        self.assertTrue(any("no original Hermes frontmatter" in w for w in result.warnings))


class SourceManifestTest(unittest.TestCase):
    def test_flat_triggers_become_activation_keywords(self) -> None:
        manifest = source_manifest({"name": "demo", "triggers": ["deploy", "ship"]})
        self.assertEqual(manifest["activation"]["keywords"], ["deploy", "ship"])

    def test_nested_activation_passes_through(self) -> None:
        manifest = source_manifest({"name": "demo", "activation": {"keywords": ["deploy"]}})
        self.assertEqual(manifest["activation"]["keywords"], ["deploy"])

    def test_keywords_are_synthesized_from_the_name(self) -> None:
        manifest = source_manifest({"name": "k8s-deploy"})
        self.assertEqual(manifest["activation"]["keywords"], ["k8s", "deploy"])

    def test_short_entries_are_filtered_before_truncation(self) -> None:
        # enforce_limits filters <3-byte entries first, so a short entry can
        # never consume a slot in the cap.
        manifest = source_manifest(
            {"name": "demo", "activation": {"keywords": ["ab"] + [f"kw{i}" for i in range(25)]}}
        )
        keywords = manifest["activation"]["keywords"]
        self.assertNotIn("ab", keywords)
        self.assertEqual(len(keywords), 20)

    def test_empty_frontmatter_is_safe(self) -> None:
        manifest = source_manifest(None)
        self.assertEqual(manifest["activation"]["keywords"], [])
        self.assertIsNone(manifest["name"])


if __name__ == "__main__":
    unittest.main()
