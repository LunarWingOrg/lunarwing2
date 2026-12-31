"""Unit tests for CLI argument wiring and read-only skill reports."""

from __future__ import annotations

import unittest
from unittest import mock

from hermes_kawarimi.cli import (
    _dry_run_unreachable,
    _plan_from_args,
    _planned_steps,
    _render_skills,
    build_parser,
)
from hermes_kawarimi.model import MappedSkill


def _plan(argv: list[str]):
    args = build_parser().parse_args(argv)
    return _plan_from_args(args)


def _skill_md(budget: int) -> str:
    return (
        "---\nname: demo\nversion: 1.2.3\ndescription: deploy helper\n"
        f"activation:\n  keywords:\n    - deploy\n  max_context_tokens: {budget}\n"
        "---\n\nPrompt.\n"
    )


class PlanFromArgsTest(unittest.TestCase):
    def test_database_backend_wires_through(self) -> None:
        plan = _plan(["import", "--tenant", "kageho", "--database-backend", "libsql-local"])
        self.assertEqual(plan.database_backend, "libsql-local")

    def test_database_backend_defaults_to_empty(self) -> None:
        self.assertEqual(_plan(["import", "--tenant", "kageho"]).database_backend, "")

    def test_planned_steps_name_the_postgres_window_by_default(self) -> None:
        steps = _planned_steps(_plan(["import", "--tenant", "kageho"]))
        joined = " ".join(steps)
        self.assertIn("start-pg", joined)
        self.assertIn("--database-backend postgres", joined)

    def test_planned_steps_drop_start_pg_for_libsql(self) -> None:
        steps = _planned_steps(
            _plan(["import", "--tenant", "kageho", "--database-backend", "libsql-local"])
        )
        joined = " ".join(steps)
        self.assertNotIn("start-pg", joined)
        self.assertIn("libsql_vector_idx", joined)
        self.assertIn("--database-backend libsql-local", joined)

    def test_worker_flags_wire_through(self) -> None:
        plan = _plan(
            [
                "import",
                "--tenant",
                "kageho",
                "--with-pebble",
                "--with-opencode",
                "--with-kimi",
                "--with-toolchains",
            ]
        )
        self.assertFalse(plan.with_nanocode)
        self.assertTrue(plan.with_pebble)
        self.assertTrue(plan.with_opencode)
        self.assertTrue(plan.with_kimi)
        self.assertTrue(plan.with_toolchains)

    def test_defaults_are_safe(self) -> None:
        plan = _plan(["import", "--tenant", "kageho"])
        self.assertFalse(plan.apply)
        self.assertFalse(plan.start)
        self.assertFalse(plan.with_kimi)

    def test_apply_and_start(self) -> None:
        plan = _plan(["import", "--tenant", "kageho", "--apply", "--start"])
        self.assertTrue(plan.apply)
        self.assertTrue(plan.start)


class DryRunUnreachableTest(unittest.TestCase):
    """The dry run's reachability note must never break the dry run."""

    def _mapped(self, budget: int) -> MappedSkill:
        return MappedSkill(name="demo", source_rel="demo", skill_md=_skill_md(budget))

    def test_oversized_skill_is_reported(self) -> None:
        note = _dry_run_unreachable(self._mapped(4096))
        self.assertIn("4096", note)
        self.assertIn("4000", note)

    def test_fitting_skill_is_not_reported(self) -> None:
        self.assertIsNone(_dry_run_unreachable(self._mapped(2000)))

    def _report(self, skill: MappedSkill) -> str:
        lines = []
        with mock.patch("hermes_kawarimi.cli.out", lambda msg="": lines.append(msg)):
            _render_skills([skill])
        return "\n".join(lines)

    def test_dry_run_names_the_affected_selector_and_scopes_the_advice(self) -> None:
        skill = self._mapped(0)
        skill.skill_md = skill.skill_md.replace("Prompt.", "é" * 9000)
        report = self._report(skill)
        self.assertIn("native selector: skipped", report)
        self.assertIn("stock Engine V2: fits", report)
        self.assertIn("only the native selector", report)
        self.assertNotIn("UNREACHABLE", report)

    def test_missing_pyyaml_reports_unchecked_without_a_mapper_warning(self) -> None:
        with mock.patch.dict("sys.modules", {"yaml": None}):
            report = self._report(self._mapped(4096))
        self.assertIn("budget unchecked", report)
        self.assertIn("PyYAML", report)
        self.assertIn("with warnings     : 1", report)
        self.assertNotIn("UNREACHABLE", report)

    def test_unparseable_skill_md_reports_unchecked(self) -> None:
        skill = MappedSkill(name="demo", source_rel="demo", skill_md="no frontmatter\n")
        self.assertIn("budget unchecked", _dry_run_unreachable(skill))


if __name__ == "__main__":
    unittest.main()
