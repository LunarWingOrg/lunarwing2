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
from hermes_kawarimi.config import ImportPlan
from hermes_kawarimi.loader import (
    ImportResult,
    _install_skills,
    _probe_messages,
    _skills_dir,
    _verify_installed_skill,
)
from hermes_kawarimi.model import HermesSkill, MappedAgent, MappedSkill
from hermes_kawarimi.skills_install import SkillInstallError, source_manifest
from hermes_kawarimi.skills_mapper import map_skill

# Verification takes the tenant's effective limits explicitly: defaulting them
# would let a test pass against stock limits while a configured tenant differs.
_BUDGET = {"max_active_skills": 3, "max_context_tokens": 4000}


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
            _verify_installed_skill(
                "demo", path, mapped, result, **_BUDGET
            )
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
            _verify_installed_skill(
                "demo", path, MappedAgent(skills=[source]), result, **_BUDGET
            )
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
            _verify_installed_skill(
                "demo", path, MappedAgent(skills=[source]), result, **_BUDGET
            )
            self.assertIn(
                "version: source '1.10' != installed '1.2.3'",
                result.skill_checks[0]["field_differences"],
            )
            self.assertTrue(any("field differs" in w for w in result.warnings))

    def test_plain_source_still_checks_the_installed_budget(self) -> None:
        skill = map_skill(HermesSkill(dir_name="demo", source_rel="demo", raw="Plain prompt."))
        with tempfile.TemporaryDirectory() as tmp:
            result = ImportResult()
            _install_skills(
                {"SKILLS_DIR": tmp, "SKILLS_MAX_CONTEXT_TOKENS": "1000"},
                ImportPlan(),
                MappedAgent(skills=[skill]),
                result,
            )
        self.assertTrue(any("no original Hermes frontmatter" in w for w in result.warnings))
        check = result.skill_checks[0]
        self.assertFalse(check["source_compared"])
        self.assertEqual(check["checks"], [])
        self.assertIn("native selector: skipped", check["unreachable"])
        self.assertIn("stock Engine V2: fits", check["unreachable"])
        self.assertFalse(any("installed but unreachable" in w for w in result.warnings))

    def test_unreadable_installed_file_is_a_warning(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            result = ImportResult()
            _verify_installed_skill(
                "demo",
                str(Path(tmp) / "missing"),
                MappedAgent(skills=[_skill()]),
                result,
                **_BUDGET,
            )
            self.assertEqual(result.skill_checks, [])
            self.assertTrue(any("could not re-read" in w for w in result.warnings))


class InstalledFilesTest(unittest.TestCase):
    """Files a skill needs, checked separately from selection and execution.

    Selection reads ``SKILL.md`` alone, so a skill whose prompt names a script
    or an asset selects identically when that file never landed. These cases
    are the file half of the Run 893 finding: a missing, changed or unexpected
    file, and a source file the write path could not carry, must each be
    reported even though every selection check passes.
    """

    def _install(self, root: Path, files: dict[str, str], skill_md: str | None = None) -> str:
        dest = root / "demo"
        for rel_path, content in files.items():
            target = dest / rel_path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")
        dest.mkdir(parents=True, exist_ok=True)
        (dest / "SKILL.md").write_text(skill_md or _skill().skill_md, encoding="utf-8")
        return str(dest)

    def _source(self, **kwargs) -> MappedSkill:
        skill = _skill()
        for key, value in kwargs.items():
            setattr(skill, key, value)
        return skill

    def _verify(self, path: str, source: MappedSkill) -> ImportResult:
        result = ImportResult()
        _verify_installed_skill(
            "demo", path, MappedAgent(skills=[source]), result, **_BUDGET
        )
        return result

    def test_faithful_files_report_nothing(self) -> None:
        source = self._source(sidecars={"scripts/run.py": "print(1)\n"})
        with tempfile.TemporaryDirectory() as tmp:
            path = self._install(Path(tmp), {"scripts/run.py": "print(1)\n"})
            result = self._verify(path, source)
        files = result.skill_checks[0]["files"]
        self.assertEqual(files["written"], 1)
        self.assertEqual(files["missing"], [])
        self.assertEqual(files["changed"], [])
        self.assertEqual(files["unexpected"], [])
        self.assertEqual(files["not_installed"], {})
        # Selection still passes and no file warning was added.
        self.assertTrue(all(c["ok"] for c in result.skill_checks[0]["checks"]))
        self.assertEqual(result.warnings, [])

    def test_missing_sidecar_is_reported_although_selection_passes(self) -> None:
        source = self._source(sidecars={"scripts/run.py": "print(1)\n"})
        with tempfile.TemporaryDirectory() as tmp:
            path = self._install(Path(tmp), {})
            result = self._verify(path, source)
        self.assertEqual(result.skill_checks[0]["files"]["missing"], ["scripts/run.py"])
        self.assertTrue(all(c["ok"] for c in result.skill_checks[0]["checks"]))
        self.assertTrue(any("required file missing" in w for w in result.warnings))

    def test_changed_sidecar_is_reported(self) -> None:
        source = self._source(sidecars={"scripts/run.py": "print(1)\n"})
        with tempfile.TemporaryDirectory() as tmp:
            path = self._install(Path(tmp), {"scripts/run.py": "print(2)\n"})
            result = self._verify(path, source)
        self.assertEqual(result.skill_checks[0]["files"]["changed"], ["scripts/run.py"])
        self.assertTrue(any("differs from the imported text" in w for w in result.warnings))

    def test_installed_sidecars_are_compared_byte_for_byte(self) -> None:
        source = self._source(sidecars={"scripts/run.py": "hello\n"})
        with tempfile.TemporaryDirectory() as tmp:
            path = self._install(Path(tmp), source.sidecars)
            for data in (b"hello\r\n", b"hello\r", b"hello\n!", b"\xff\xfe\x00"):
                with self.subTest(data=data):
                    (Path(path) / "scripts/run.py").write_bytes(data)
                    result = self._verify(path, source)
                    check = result.skill_checks[0]
                    self.assertEqual(check["files"]["changed"], ["scripts/run.py"])
                    self.assertEqual(check["files"]["missing"], [])
                    self.assertTrue(all(c["ok"] for c in check["checks"]))
                    self.assertTrue(
                        any("differs" in w and "scripts/run.py" in w for w in result.warnings)
                    )

    def test_unexpected_file_is_reported(self) -> None:
        source = self._source(sidecars={"scripts/run.py": "print(1)\n"})
        with tempfile.TemporaryDirectory() as tmp:
            path = self._install(
                Path(tmp), {"scripts/run.py": "print(1)\n", "stray.txt": "x"}
            )
            result = self._verify(path, source)
        self.assertEqual(result.skill_checks[0]["files"]["unexpected"], ["stray.txt"])
        self.assertTrue(any("unexpected file" in w for w in result.warnings))

    def test_source_file_the_writer_cannot_carry_is_named(self) -> None:
        source = self._source(
            skipped_sidecars={"assets/logo.png": "unreadable (99 bytes)"}
        )
        with tempfile.TemporaryDirectory() as tmp:
            path = self._install(Path(tmp), {})
            result = self._verify(path, source)
        self.assertEqual(
            result.skill_checks[0]["files"]["not_installed"],
            {"assets/logo.png": "unreadable (99 bytes)"},
        )
        warning = next(w for w in result.warnings if "source file not installed" in w)
        self.assertIn("assets/logo.png", warning)
        self.assertIn("unreadable", warning)

    def test_unreadable_installed_sidecar_counts_as_missing(self) -> None:
        source = self._source(sidecars={"assets/notes.txt": "text"})
        with tempfile.TemporaryDirectory() as tmp:
            path = self._install(Path(tmp), {})
            # Reading a directory fails even when the suite runs as root.
            (Path(path) / "assets/notes.txt").mkdir(parents=True)
            result = self._verify(path, source)
        self.assertEqual(result.skill_checks[0]["files"]["missing"], ["assets/notes.txt"])
        self.assertEqual(result.skill_checks[0]["files"]["changed"], [])

    def test_end_to_end_install_reports_an_omitted_asset(self) -> None:
        """Extraction -> mapping -> install -> verification, one skill."""
        from hermes_kawarimi.model import HermesAgentSnapshot
        from hermes_kawarimi.skills_extract import extract_skills
        from hermes_kawarimi.skills_install import install_skills

        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "home"
            skill_dir = home / "skills" / "demo"
            (skill_dir / "assets").mkdir(parents=True)
            (skill_dir / "SKILL.md").write_text(_skill().skill_md, encoding="utf-8")
            (skill_dir / "assets" / "notes.txt").write_bytes(b"keep me\r\nsecond line\r")
            (skill_dir / "assets" / "empty.txt").write_bytes(b"")
            (skill_dir / "assets" / "logo.png").write_bytes(b"\x89PNG\r\n\x1a\n\xff\xfe")

            snap = HermesAgentSnapshot(source_path=str(home))
            extract_skills(home, snap)
            row = map_skill(snap.skills[0])
            self.assertIsNotNone(row)

            skills_dir = Path(tmp) / "skills"
            install_skills([row], skills_dir)
            self.assertEqual(
                (skills_dir / "demo/assets/notes.txt").read_bytes(), b"keep me\nsecond line\n"
            )
            result = self._verify(str(skills_dir / "demo"), row)

        files = result.skill_checks[0]["files"]
        self.assertEqual(files["written"], 1)
        self.assertEqual(files["missing"], [])
        self.assertEqual(files["changed"], [])
        self.assertEqual(files["unexpected"], [])
        # Both textless assets are named, with distinct reasons, and selection
        # passes anyway — which is exactly why the file check is separate.
        self.assertEqual(
            files["not_installed"],
            {"assets/empty.txt": "empty (0 bytes)", "assets/logo.png": "unreadable (10 bytes)"},
        )
        self.assertTrue(all(c["ok"] for c in result.skill_checks[0]["checks"]))
        self.assertEqual(result.skill_checks[0]["field_differences"], [])
        warned = [w for w in result.warnings if "not installed" in w]
        self.assertEqual(len(warned), 2)


class UnreachableSkillTest(unittest.TestCase):
    """Check the two selection budgets independently of source fidelity."""

    def _write(self, root: Path, skill_md: str) -> str:
        dest = root / "demo"
        dest.mkdir(parents=True, exist_ok=True)
        (dest / "SKILL.md").write_text(skill_md, encoding="utf-8")
        return str(dest)

    def _budget_skill(self, budget: int) -> MappedSkill:
        skill_md = (
            "---\nname: demo\nversion: 1.2.3\ndescription: deploy helper\n"
            f"activation:\n  keywords:\n    - deploy\n  max_context_tokens: {budget}\n"
            "---\n\nPrompt.\n"
        )
        return _skill(
            skill_md=skill_md,
            source_frontmatter={
                "name": "demo",
                "version": "1.2.3",
                "description": "deploy helper",
                "activation": {"keywords": ["deploy"], "max_context_tokens": budget},
            },
        )

    def _verify(self, skill: MappedSkill, **budget: int) -> ImportResult:
        result = ImportResult()
        with tempfile.TemporaryDirectory() as tmp:
            path = self._write(Path(tmp), skill.skill_md)
            _verify_installed_skill("demo", path, MappedAgent(skills=[skill]), result, **budget)
        return result

    def test_budget_above_the_tenant_limit_is_reported(self) -> None:
        # The kestrel-runbook rehearsal case: 4096 declared against a stock 4000.
        result = self._verify(self._budget_skill(4096), **_BUDGET)
        self.assertIn("4096", result.skill_checks[0]["unreachable"])
        self.assertTrue(
            any(
                "native selector: skipped" in w and "stock Engine V2: skipped" in w
                for w in result.warnings
            )
        )

    def test_budget_within_the_tenant_limit_is_reachable(self) -> None:
        result = self._verify(self._budget_skill(2000), **_BUDGET)
        self.assertIsNone(result.skill_checks[0]["unreachable"])
        self.assertFalse(any("unreachable" in w for w in result.warnings))

    def test_raised_native_budget_still_reports_the_fixed_v2_limit(self) -> None:
        # Engine V2 passes max_tokens=4000 whatever the tenant configures (#1255).
        result = self._verify(
            self._budget_skill(4096), max_active_skills=3, max_context_tokens=5000
        )
        note = result.skill_checks[0]["unreachable"]
        self.assertIn("Engine V2", note)
        self.assertIn("5000", note)

    def test_budget_above_both_limits_reports_the_native_limit(self) -> None:
        result = self._verify(
            self._budget_skill(9000), max_active_skills=3, max_context_tokens=5000
        )
        note = result.skill_checks[0]["unreachable"]
        self.assertIn("SKILLS_MAX_CONTEXT_TOKENS", note)

    def test_oversized_prompt_is_rejected_before_selection(self) -> None:
        skill = self._budget_skill(100)
        skill.skill_md = skill.skill_md.replace("Prompt.", "x" * 40_000)
        result = self._verify(skill, **_BUDGET)
        self.assertIn("rejected at discovery", result.skill_checks[0]["unreachable"])
        self.assertFalse(any("skipped" in w for w in result.warnings))

    def test_invalid_tenant_limits_warn_without_assuming_defaults(self) -> None:
        result = ImportResult()
        with tempfile.TemporaryDirectory() as tmp:
            _install_skills(
                {"SKILLS_DIR": tmp, "SKILLS_MAX_ACTIVE": "-1", "SKILLS_MAX_CONTEXT_TOKENS": "junk"},
                ImportPlan(),
                MappedAgent(skills=[self._budget_skill(4096)]),
                result,
            )
        self.assertTrue(result.ok)
        warnings = " ".join(result.warnings)
        self.assertIn("indeterminate", warnings)
        self.assertIn("SKILLS_MAX_ACTIVE", warnings)
        self.assertIn("SKILLS_MAX_CONTEXT_TOKENS", warnings)
        self.assertNotIn("junk", warnings)
        self.assertNotIn("native selector: skipped", warnings)
        self.assertIn("stock Engine V2: skipped", warnings)
        self.assertFalse(result.skill_checks[0]["native_limits_valid"])
        self.assertTrue(result.skill_checks[0]["checks"])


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
