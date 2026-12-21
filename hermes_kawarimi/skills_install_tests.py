"""Tests for the skills write path and its selection-fidelity check.

The installer's contract is that a flattened import lands where LunarWing's
single-level discovery reads it, that a collision is resolved before anything
is written, and that an installed file is measured against its source rather
than assumed faithful.
"""

from __future__ import annotations

import os
import stat
import tempfile
import unittest
from pathlib import Path

from hermes_kawarimi.model import MappedSkill
from hermes_kawarimi.skills_install import (
    MAX_PROMPT_FILE_SIZE,
    SkillInstallError,
    compare_fields,
    effective_budget,
    engine_v2_token_cost,
    install_skills,
    parse_installed_manifest,
    prompt_content,
    resolve_destinations,
    score_manifest,
    skill_context_token_cost,
    unreachable_reason,
    verify_selection,
)


def _skill(
    name: str = "demo",
    source_rel: str = "demo",
    skill_md: str | None = None,
    sidecars: dict[str, str] | None = None,
) -> MappedSkill:
    if skill_md is None:
        skill_md = (
            "---\nname: demo\nversion: 1.2.3\ndescription: deploy helper\n"
            "activation:\n  keywords:\n    - deploy\n  max_context_tokens: 2000\n"
            "---\n\nPrompt.\n"
        )
    return MappedSkill(
        name=name,
        source_rel=source_rel,
        skill_md=skill_md,
        sidecars=sidecars or {},
    )


class ResolveDestinationsTest(unittest.TestCase):
    def test_single_skill_is_installable(self) -> None:
        installable, rejected = resolve_destinations([_skill()])
        self.assertEqual([s.name for s in installable], ["demo"])
        self.assertEqual(rejected, [])

    def test_flattening_collision_rejects_both_sources(self) -> None:
        skills = [
            _skill(source_rel="a/demo"),
            _skill(source_rel="b/demo"),
            _skill(name="other", source_rel="c/other"),
        ]
        installable, rejected = resolve_destinations(skills)

        self.assertEqual([s.source_rel for s in installable], ["c/other"])
        self.assertEqual(len(rejected), 1)
        self.assertIn("a/demo", rejected[0])
        self.assertIn("b/demo", rejected[0])
        self.assertIn("skills/demo/", rejected[0])

    def test_unusable_name_is_rejected(self) -> None:
        installable, rejected = resolve_destinations([_skill(name="../escape")])
        self.assertEqual(installable, [])
        self.assertEqual(len(rejected), 1)
        self.assertIn("unusable destination name", rejected[0])


class InstallTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.skills_dir = self.root / "skills"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_writes_skill_md_and_sidecars_where_discovery_reads_them(self) -> None:
        report = install_skills(
            [_skill(sidecars={"scripts/run.py": "print(1)\n", "refs/api.md": "# api\n"})],
            self.skills_dir,
        )

        self.assertTrue(report.ok)
        self.assertEqual(len(report.installed), 1)
        self.assertTrue((self.skills_dir / "demo" / "SKILL.md").is_file())
        self.assertEqual(
            (self.skills_dir / "demo" / "scripts" / "run.py").read_text(), "print(1)\n"
        )
        self.assertEqual((self.skills_dir / "demo" / "refs" / "api.md").read_text(), "# api\n")

    def test_installed_tree_is_readable_by_the_tenant_daemon(self) -> None:
        install_skills([_skill(sidecars={"scripts/run.py": "x\n"})], self.skills_dir)

        skill_md = self.skills_dir / "demo" / "SKILL.md"
        self.assertEqual(stat.S_IMODE(skill_md.stat().st_mode), 0o644)
        self.assertEqual(stat.S_IMODE(skill_md.parent.stat().st_mode), 0o755)
        self.assertEqual(
            stat.S_IMODE((self.skills_dir / "demo" / "scripts").stat().st_mode), 0o755
        )

    def test_collision_writes_nothing_for_the_colliding_name(self) -> None:
        report = install_skills(
            [_skill(source_rel="a/demo"), _skill(source_rel="b/demo")], self.skills_dir
        )

        self.assertFalse(report.ok)
        self.assertEqual(report.installed, [])
        self.assertFalse((self.skills_dir / "demo").exists())

    def test_repeat_import_replaces_rather_than_merges(self) -> None:
        install_skills([_skill(sidecars={"scripts/old.py": "old\n"})], self.skills_dir)
        install_skills([_skill(sidecars={"scripts/new.py": "new\n"})], self.skills_dir)

        skill_dir = self.skills_dir / "demo"
        self.assertTrue((skill_dir / "scripts" / "new.py").is_file())
        self.assertFalse((skill_dir / "scripts" / "old.py").exists())

    def test_repeat_import_is_byte_identical(self) -> None:
        skills = [_skill(sidecars={"scripts/run.py": "print(1)\n"})]
        install_skills(skills, self.skills_dir)
        first = (self.skills_dir / "demo" / "SKILL.md").read_bytes()
        install_skills(skills, self.skills_dir)
        self.assertEqual((self.skills_dir / "demo" / "SKILL.md").read_bytes(), first)

    def test_sidecar_path_escape_is_refused(self) -> None:
        report = install_skills(
            [_skill(name="evil", source_rel="x", sidecars={"../escape.txt": "boom"})],
            self.skills_dir,
        )

        self.assertFalse(report.ok)
        self.assertIn("escapes the skill directory", report.rejected[0])
        self.assertFalse((self.skills_dir / "escape.txt").exists())

    def test_oversized_skill_md_is_flagged(self) -> None:
        big = "x" * (MAX_PROMPT_FILE_SIZE + 1)
        report = install_skills(
            [_skill(skill_md=f"---\nname: demo\n---\n\n{big}\n")], self.skills_dir
        )
        # Written, but reported: LunarWing rejects the file at discovery.
        self.assertEqual(len(report.installed), 1)
        self.assertTrue(
            any(f"> {MAX_PROMPT_FILE_SIZE}" in w and "rejects" in w for w in report.warnings)
        )

    def test_no_staging_directories_are_left_behind(self) -> None:
        install_skills([_skill()], self.skills_dir)
        leftovers = [p.name for p in self.skills_dir.iterdir() if p.name.startswith(".")]
        self.assertEqual(leftovers, [])


class SelectionFidelityTest(unittest.TestCase):
    def test_veto_survives_install(self) -> None:
        skill_md = (
            "---\nname: demo\ndescription: deploy\n"
            "activation:\n  keywords:\n    - deploy\n"
            "  exclude_keywords:\n    - \"禁止\"\n  max_context_tokens: 64\n"
            "---\n\nPrompt.\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            report = install_skills([_skill(skill_md=skill_md)], Path(tmp) / "skills")
            installed = parse_installed_manifest(
                (Path(report.installed[0].path) / "SKILL.md").read_text(encoding="utf-8")
            )

        self.assertEqual(score_manifest(installed, "deploy the app"), 10)
        self.assertEqual(score_manifest(installed, "deploy 禁止"), 0)

    def test_must_match_and_must_not_both_agree(self) -> None:
        manifest = parse_installed_manifest(
            "---\nname: demo\nactivation:\n  keywords:\n    - deploy\n"
            "  exclude_keywords:\n    - \"禁止\"\n---\n\nPrompt.\n"
        )
        checks = verify_selection(
            manifest, manifest, [("please deploy", True), ("please deploy 禁止", False)]
        )
        self.assertTrue(all(c.ok for c in checks))

    def test_lost_veto_is_reported_not_assumed(self) -> None:
        source = parse_installed_manifest(
            "---\nname: demo\nactivation:\n  keywords:\n    - deploy\n"
            "  exclude_keywords:\n    - \"禁止\"\n---\n\nPrompt.\n"
        )
        installed = parse_installed_manifest(
            "---\nname: demo\nactivation:\n  keywords:\n    - deploy\n---\n\nPrompt.\n"
        )
        checks = verify_selection(source, installed, [("deploy 禁止", False)])
        self.assertFalse(checks[0].ok)
        self.assertEqual(checks[0].source_score, 0)
        self.assertEqual(checks[0].installed_score, 10)

    def test_unicode_veto_with_trailing_space_still_matches(self) -> None:
        manifest = parse_installed_manifest(
            "---\nname: demo\nactivation:\n  keywords:\n    - deploy\n"
            "  exclude_keywords:\n    - \"非 \"\n---\n\nPrompt.\n"
        )
        self.assertEqual(score_manifest(manifest, "deploy 非 prod"), 0)
        self.assertEqual(score_manifest(manifest, "deploy 非常"), 10)

    def test_short_entries_score_like_the_registry_does(self) -> None:
        manifest = {
            "name": "demo",
            "activation": {"keywords": ["ab", "abc"], "tags": ["ø", "ops"]},
        }
        # enforce_limits drops <3-byte keywords and tags at *load* time, which
        # skills_mapper already mirrors; a manifest that still carries one is
        # scored by the selector as-is. score_manifest is that selector, so it
        # must not filter entries the registry would have kept.
        self.assertEqual(score_manifest(manifest, "ab"), 10)
        # "abc" matches both entries: exact for "abc" (10) plus substring for
        # "ab" (5), which is what the selector computes.
        self.assertEqual(score_manifest(manifest, "abc"), 15)
        self.assertEqual(score_manifest(manifest, "ops"), 3)

    def test_word_match_trims_only_the_ends_of_a_word(self) -> None:
        # Rust trims non-alphanumerics from the word's ends and compares the
        # keyword unchanged, so an interior hyphen is still an exact match.
        manifest = {"activation": {"keywords": ["k8s-deploy"]}}
        self.assertEqual(score_manifest(manifest, "run k8s-deploy now"), 10)
        self.assertEqual(score_manifest(manifest, "run k8s-deployments now"), 5)

    def test_unicode_keyword_does_not_collapse_to_an_empty_word(self) -> None:
        manifest = {"activation": {"keywords": ["デプロイ"]}}
        self.assertEqual(score_manifest(manifest, "unrelated text"), 0)

    def test_short_pattern_is_kept_by_enforce_limits(self) -> None:
        # patterns are truncated to their cap but never length-filtered.
        manifest = {"activation": {"patterns": ["ab"]}}
        self.assertEqual(score_manifest(manifest, "has ab inside"), 20)

    def test_scoring_is_capped_like_the_selector(self) -> None:
        manifest = {
            "name": "demo",
            "activation": {"keywords": [f"kw{i}" for i in range(20)]},
        }
        message = " ".join(f"kw{i}" for i in range(20))
        self.assertEqual(score_manifest(manifest, message), 30)

    def test_empty_message_scores_zero(self) -> None:
        manifest = parse_installed_manifest(
            "---\nname: demo\nactivation:\n  keywords:\n    - deploy\n---\n\nP.\n"
        )
        self.assertEqual(score_manifest(manifest, ""), 0)

    def test_field_comparison_reports_version_and_budget_drift(self) -> None:
        source = parse_installed_manifest(
            "---\nname: demo\nversion: \"1.10\"\nactivation:\n"
            "  keywords:\n    - deploy\n  max_context_tokens: 64\n---\n\nP.\n"
        )
        installed = parse_installed_manifest(
            "---\nname: demo\nversion: \"1.1\"\nactivation:\n"
            "  keywords:\n    - deploy\n  max_context_tokens: 2000\n---\n\nP.\n"
        )
        differences = compare_fields(source, installed)

        self.assertTrue(any("version" in d for d in differences))
        self.assertTrue(any("max_context_tokens" in d for d in differences))

    def test_identical_manifests_report_no_differences(self) -> None:
        manifest = parse_installed_manifest(
            "---\nname: demo\nversion: 1.2.3\nactivation:\n  keywords:\n    - deploy\n"
            "  max_context_tokens: 64\n---\n\nP.\n"
        )
        self.assertEqual(compare_fields(manifest, manifest), [])


class InstallSafetyTest(unittest.TestCase):
    """Permissions and symlink handling on the destination tree itself."""

    def _skill_md(self) -> str:
        return (
            "---\nname: demo\nversion: 1.2.3\ndescription: deploy helper\n"
            "activation:\n  keywords:\n    - deploy\n  max_context_tokens: 2000\n"
            "---\n\nPrompt.\n"
        )

    def _mapped(self) -> MappedSkill:
        return MappedSkill(name="demo", source_rel="demo", skill_md=self._skill_md())

    def test_skills_dir_is_readable_under_a_restrictive_umask(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            skills_dir = root / "state" / "skills"
            previous = os.umask(0o077)
            try:
                install_skills([self._mapped()], skills_dir)
            finally:
                os.umask(previous)
            self.assertEqual(stat.S_IMODE(skills_dir.stat().st_mode), 0o755)
            self.assertEqual(
                stat.S_IMODE((skills_dir / "demo" / "SKILL.md").stat().st_mode), 0o644
            )

    def test_created_ancestors_are_readable_too(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            skills_dir = root / "state" / "skills"
            previous = os.umask(0o077)
            try:
                install_skills([self._mapped()], skills_dir)
            finally:
                os.umask(previous)
            self.assertEqual(stat.S_IMODE((root / "state").stat().st_mode), 0o755)

    def test_symlinked_ancestor_is_refused_before_anything_is_created(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            outside = root / "outside"
            outside.mkdir()
            (root / "link").symlink_to(outside, target_is_directory=True)
            with self.assertRaises(SkillInstallError):
                install_skills([self._mapped()], root / "link" / "skills")
            self.assertEqual(list(outside.iterdir()), [])

    def test_symlinked_skills_dir_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            outside = root / "outside"
            outside.mkdir()
            (root / "skills").symlink_to(outside, target_is_directory=True)
            with self.assertRaises(SkillInstallError):
                install_skills([self._mapped()], root / "skills")

    def test_replacing_an_existing_install_leaves_no_backup_behind(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skills_dir = Path(tmp) / "skills"
            install_skills([self._mapped()], skills_dir)
            install_skills([self._mapped()], skills_dir)
            leftovers = [p.name for p in skills_dir.iterdir() if p.name.startswith(".demo")]
            self.assertEqual(leftovers, [])
            self.assertEqual((skills_dir / "demo" / "SKILL.md").read_text(), self._skill_md())

    def test_replacing_a_regular_file_destination_does_not_fail(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skills_dir = Path(tmp) / "skills"
            skills_dir.mkdir()
            (skills_dir / "demo").write_text("not a directory", encoding="utf-8")
            report = install_skills([self._mapped()], skills_dir)
            self.assertTrue(report.ok)
            self.assertTrue((skills_dir / "demo" / "SKILL.md").is_file())


class PromptContentTest(unittest.TestCase):
    """The body LunarWing loads, ported from ``parse_skill_md``."""

    def test_body_is_everything_after_the_closing_delimiter(self) -> None:
        self.assertEqual(
            prompt_content("---\nname: x\n---\n\nHello.\n"),
            "Hello.\n",
        )

    def test_bom_and_leading_newlines_are_stripped(self) -> None:
        self.assertEqual(prompt_content("\ufeff\n---\nname: x\n---\n\nHello.\n"), "Hello.\n")

    def test_trailing_characters_on_the_opening_delimiter_are_skipped(self) -> None:
        self.assertEqual(prompt_content("--- \nname: x\n---\n\nHello.\n"), "Hello.\n")

    def test_missing_frontmatter_is_unparseable(self) -> None:
        self.assertIsNone(prompt_content("no frontmatter here"))

    def test_unterminated_frontmatter_is_unparseable(self) -> None:
        self.assertIsNone(prompt_content("---\nname: x\n\nHello.\n"))

    def test_multi_byte_body_is_measured_in_bytes(self) -> None:
        manifest = {"activation": {"max_context_tokens": 2000}}
        body = "é" * 100  # 200 UTF-8 bytes
        self.assertEqual(skill_context_token_cost(manifest, body), 2000)


class TokenCostTest(unittest.TestCase):
    """``skill_context_token_cost`` and Engine V2's own cost rule."""

    def test_declared_budget_is_the_cost_when_the_prompt_fits(self) -> None:
        self.assertEqual(
            skill_context_token_cost({"activation": {"max_context_tokens": 4096}}, "short"),
            4096,
        )

    def test_oversized_prompt_costs_its_estimate(self) -> None:
        body = "x" * 40_000  # ~10,000 estimated tokens, far above 2 * 100
        self.assertEqual(
            skill_context_token_cost({"activation": {"max_context_tokens": 100}}, body),
            10_000,
        )

    def test_cost_is_never_zero(self) -> None:
        self.assertEqual(skill_context_token_cost({"activation": {"max_context_tokens": 0}}, ""), 1)

    def test_missing_budget_uses_the_serde_default(self) -> None:
        # ActivationCriteria defaults max_context_tokens to 2000, not 0.
        self.assertEqual(skill_context_token_cost({}, "x" * 8), 2000)

    def test_missing_activation_block_uses_the_serde_default(self) -> None:
        self.assertEqual(skill_context_token_cost({"activation": None}, "x" * 8), 2000)

    def test_non_integer_budget_falls_back_to_the_default(self) -> None:
        self.assertEqual(
            skill_context_token_cost({"activation": {"max_context_tokens": "4096"}}, "x" * 8),
            2000,
        )

    def test_v2_cost_ignores_the_prompt_size(self) -> None:
        # Engine V2 charges the declared budget directly, with no fallback.
        self.assertEqual(
            engine_v2_token_cost({"activation": {"max_context_tokens": 100}}),
            100,
        )

    def test_bridge_carries_the_deserialized_default_to_v2(self) -> None:
        self.assertEqual(engine_v2_token_cost({"activation": {"keywords": ["deploy"]}}), 2000)


class EffectiveBudgetTest(unittest.TestCase):
    """``SkillsConfig::resolve`` semantics for an unset or bad value."""

    def test_unset_keeps_the_defaults(self) -> None:
        self.assertEqual(effective_budget({}), (3, 4000))

    def test_configured_values_win(self) -> None:
        self.assertEqual(
            effective_budget({"SKILLS_MAX_ACTIVE": "5", "SKILLS_MAX_CONTEXT_TOKENS": "9000"}),
            (5, 9000),
        )

    def test_unsigned_decimal_including_zero_and_optional_plus(self) -> None:
        self.assertEqual(
            effective_budget({"SKILLS_MAX_ACTIVE": "0", "SKILLS_MAX_CONTEXT_TOKENS": "+5000"}),
            (0, 5000),
        )

    def test_invalid_usize_is_indeterminate(self) -> None:
        for raw in ("junk", "-1", "5_000", " 5000 ", "１２", str(2**64), "9" * 5000):
            with self.subTest(raw=raw[:20]):
                self.assertEqual(effective_budget({"SKILLS_MAX_ACTIVE": raw}), (None, 4000))
                self.assertEqual(effective_budget({"SKILLS_MAX_CONTEXT_TOKENS": raw}), (3, None))

    def test_empty_value_keeps_the_default(self) -> None:
        self.assertEqual(effective_budget({"SKILLS_MAX_ACTIVE": ""}), (3, 4000))


class UnreachableReasonTest(unittest.TestCase):
    """Both selectors' budget loops, reported separately."""

    def _manifest(self, budget: int) -> dict:
        return {"activation": {"max_context_tokens": budget}}

    def test_cost_above_both_budgets(self) -> None:
        reason = unreachable_reason(
            self._manifest(4096), "short", max_context_tokens=4000, max_active_skills=3
        )
        self.assertIn("native selector: skipped", reason)
        self.assertIn("SKILLS_MAX_CONTEXT_TOKENS=4000", reason)
        self.assertIn("stock Engine V2: skipped", reason)

    def test_native_skip_does_not_imply_v2_skip(self) -> None:
        for slots, tokens, cause in (
            (3, 1000, "SKILLS_MAX_CONTEXT_TOKENS=1000"),
            (3, 0, "SKILLS_MAX_CONTEXT_TOKENS=0"),
            (0, 4000, "SKILLS_MAX_ACTIVE=0"),
        ):
            with self.subTest(slots=slots, tokens=tokens):
                reason = unreachable_reason(
                    self._manifest(2000), "short",
                    max_context_tokens=tokens, max_active_skills=slots,
                )
                self.assertIn("native selector: skipped", reason)
                self.assertIn(cause, reason)
                self.assertIn("stock Engine V2: fits", reason)
                self.assertNotIn("no prompt", reason)

    def test_zero_declaration_uses_utf8_estimate_only_on_native(self) -> None:
        reason = unreachable_reason(
            self._manifest(0), "é" * 9000, max_context_tokens=4000, max_active_skills=3
        )
        self.assertIn("native selector: skipped (token cost 4500,", reason)
        self.assertIn("stock Engine V2: fits (token cost 1,", reason)

    def test_discovery_rejects_only_above_twice_a_positive_declaration(self) -> None:
        for declared, size, rejected in (
            (100, 800, False),
            (100, 803, False),
            (100, 804, True),
            (4096, 32400, False),
            (4000, 32400, True),
        ):
            with self.subTest(declared=declared, size=size):
                reason = unreachable_reason(
                    self._manifest(declared), "x" * size,
                    max_context_tokens=4000, max_active_skills=3,
                )
                self.assertEqual("rejected at discovery" in (reason or ""), rejected)
                if rejected:
                    self.assertNotIn("skipped", reason)
                elif declared == 100:
                    self.assertIsNone(reason)
                else:
                    self.assertIn("stock Engine V2: skipped", reason)

    def test_reachable_within_both_budgets(self) -> None:
        self.assertIsNone(
            unreachable_reason(
                self._manifest(2000), "short", max_context_tokens=4000, max_active_skills=3
            )
        )

    def test_exact_fit_is_reachable(self) -> None:
        # select_skills keeps a skill when cost <= budget_remaining.
        self.assertIsNone(
            unreachable_reason(
                self._manifest(4000), "short", max_context_tokens=4000, max_active_skills=3
            )
        )

    def test_one_over_the_budget_is_unreachable(self) -> None:
        self.assertIsNotNone(
            unreachable_reason(
                self._manifest(4001), "short", max_context_tokens=4000, max_active_skills=3
            )
        )

    def test_raised_native_budget_still_reports_the_fixed_v2_budget(self) -> None:
        reason = unreachable_reason(
            self._manifest(4096), "short", max_context_tokens=5000, max_active_skills=3
        )
        self.assertIn("native selector: fits", reason)
        self.assertIn("stock Engine V2: skipped", reason)


if __name__ == "__main__":
    unittest.main()
