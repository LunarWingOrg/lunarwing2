"""Unit tests for CLI argument -> ImportPlan wiring.

No root or DB needed — these test parser/plan plumbing only.
"""

from __future__ import annotations

import unittest
from unittest import mock

from hermes_kawarimi.cli import _dry_run_unreachable, _plan_from_args, build_parser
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

    def test_missing_pyyaml_reports_nothing_rather_than_raising(self) -> None:
        # A dry run has to work without pyyaml; extract already warns about it.
        real_import = __builtins__["__import__"] if isinstance(__builtins__, dict) else __import__

        def no_yaml(name, *args, **kwargs):
            if name == "yaml":
                raise ImportError("no pyyaml")
            return real_import(name, *args, **kwargs)

        with mock.patch("builtins.__import__", side_effect=no_yaml):
            self.assertIsNone(_dry_run_unreachable(self._mapped(4096)))

    def test_unparseable_skill_md_reports_nothing(self) -> None:
        skill = MappedSkill(name="demo", source_rel="demo", skill_md="no frontmatter\n")
        self.assertIsNone(_dry_run_unreachable(skill))


if __name__ == "__main__":
    unittest.main()
