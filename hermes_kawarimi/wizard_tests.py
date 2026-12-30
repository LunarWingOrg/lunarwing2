"""Tests for the wizard's validation and its prompt fallbacks.

The wizard writes nothing, so its job is to refuse early: every check here is
one an operator would otherwise discover only after a tenant had been
provisioned.
"""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from hermes_kawarimi import wizard
from hermes_kawarimi.config import ImportPlan
from hermes_kawarimi.model import MappedAgent, MappedMemoryDoc


class SourceValidationTest(unittest.TestCase):
    def test_a_missing_home_is_an_error(self) -> None:
        errors = wizard.validate_source("/definitely/not/here")
        self.assertEqual(len(errors), 1)
        self.assertIn("not found", errors[0])

    def test_a_file_is_not_a_home(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "SOUL.md"
            path.write_text("x")
            errors = wizard.validate_source(str(path))
            self.assertIn("not a directory", errors[0])

    def test_a_real_directory_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(wizard.validate_source(tmp), [])


class PlanValidationTest(unittest.TestCase):
    def test_a_missing_tenant_is_an_error(self) -> None:
        errors = wizard.validate_plan(ImportPlan(), existing_tenants=[])
        self.assertIn("tenant name is required", errors)

    def test_an_invalid_tenant_name_is_an_error(self) -> None:
        errors = wizard.validate_plan(ImportPlan(tenant="Not A Name"), existing_tenants=[])
        self.assertTrue(errors)

    def test_a_valid_plan_passes(self) -> None:
        self.assertEqual(
            wizard.validate_plan(ImportPlan(tenant="kageho"), existing_tenants=[]), []
        )

    def test_an_existing_tenant_needs_force(self) -> None:
        plan = ImportPlan(tenant="kageho")
        errors = wizard.validate_plan(plan, existing_tenants=["kageho"])
        self.assertIn("already exists", errors[0])

        plan.force = True
        self.assertEqual(wizard.validate_plan(plan, existing_tenants=["kageho"]), [])

    def test_vision_is_refused_before_provisioning(self) -> None:
        errors = wizard.validate_plan(
            ImportPlan(tenant="t", with_vision=True), existing_tenants=[]
        )
        self.assertIn("not supported by mt-admin", errors[0])

    def test_the_retired_worker_is_refused(self) -> None:
        errors = wizard.validate_plan(
            ImportPlan(tenant="t", with_nanocode=True), existing_tenants=[]
        )
        self.assertIn("Nanocode worker is retired", errors[0])


class ReviewTest(unittest.TestCase):
    def test_an_empty_agent_is_not_a_hermes_home(self) -> None:
        result = wizard.review(MappedAgent())
        self.assertFalse(result.ok)
        self.assertIn("not a Hermes home", result.errors[0])

    def test_warnings_are_carried_through(self) -> None:
        mapped = MappedAgent(
            memory_docs=[MappedMemoryDoc(path="SOUL.md", content="x")],
            warnings=["something odd"],
        )
        result = wizard.review(mapped)
        self.assertTrue(result.ok)
        self.assertIn("something odd", result.warnings)

    def test_an_api_backed_store_becomes_a_decision(self) -> None:
        mapped = MappedAgent(
            memory_docs=[MappedMemoryDoc(path="SOUL.md", content="x")],
            warnings=["mem0: mode 'platform' keeps facts behind an API"],
        )
        result = wizard.review(mapped)
        self.assertTrue(result.ok)
        self.assertTrue(any("--mem0-api-base" in d for d in result.decisions))

    def test_the_skill_cap_becomes_a_decision(self) -> None:
        from hermes_kawarimi.model import MappedSkill

        mapped = MappedAgent(
            memory_docs=[MappedMemoryDoc(path="SOUL.md", content="x")],
            skills=[
                MappedSkill(name=f"s{i}", source_rel=f"s{i}", skill_md="# x")
                for i in range(101)
            ],
        )
        result = wizard.review(mapped)
        self.assertTrue(any("100-skill" in d for d in result.decisions))

    def test_has_api_backed_mem0_detects_the_disk_warning(self) -> None:
        self.assertFalse(wizard._has_api_backed_mem0(MappedAgent()))
        self.assertTrue(
            wizard._has_api_backed_mem0(
                MappedAgent(warnings=["mem0: keeps facts behind an API"])
            )
        )


class PromptFallbackTest(unittest.TestCase):
    """A non-TTY run must take the plain-input path, not prompt_toolkit."""

    def test_text_uses_plain_input_off_a_tty(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.input", return_value="typed"),
        ):
            self.assertEqual(wizard._q_text("label", default="fallback"), "typed")

    def test_an_interactive_run_uses_questionary(self) -> None:
        fake = mock.Mock()
        fake.text.return_value.ask.return_value = "from-questionary"
        with (
            mock.patch.object(wizard, "_interactive", return_value=True),
            mock.patch.dict("sys.modules", {"questionary": fake}),
        ):
            self.assertEqual(wizard._q_text("label"), "from-questionary")
        fake.text.assert_called_once()

    def test_text_falls_back_to_the_default_on_empty_input(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.input", return_value=""),
        ):
            self.assertEqual(wizard._q_text("label", default="fallback"), "fallback")

    def test_exhausted_stdin_reads_as_no_answer(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.print"),
            mock.patch("builtins.input", side_effect=EOFError),
        ):
            self.assertEqual(wizard._q_text("label", default="fallback"), "fallback")

    def test_confirm_defaults_on_exhausted_stdin(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.print"),
            mock.patch("builtins.input", side_effect=EOFError),
        ):
            self.assertTrue(wizard._q_confirm("label", default=True))
            self.assertFalse(wizard._q_confirm("label", default=False))

    def test_checkbox_parses_indices(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.print"),
            mock.patch("builtins.input", return_value="1,3"),
        ):
            picked = wizard._q_checkbox("label", ["a", "b", "c"])
        self.assertEqual(picked, ["a", "c"])

    def test_checkbox_blank_picks_nothing(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.print"),
            mock.patch("builtins.input", return_value=""),
        ):
            self.assertEqual(wizard._q_checkbox("label", ["a"]), [])


def _quiet(*_args: object, **_kwargs: object) -> None:
    """Swallow the wizard's echo lines; the assertions read the plan."""


class AskTest(unittest.TestCase):
    def test_source_keeps_the_default_when_nothing_is_typed(self) -> None:
        plan = ImportPlan(source="/srv/hermes")
        with mock.patch.object(wizard, "_q_text", return_value=""):
            self.assertEqual(wizard._ask_source(plan, _quiet), "/srv/hermes")
        self.assertEqual(plan.source, "/srv/hermes")

    def test_tenant_is_stripped(self) -> None:
        plan = ImportPlan()
        with mock.patch.object(wizard, "_q_text", return_value="  kageho  "):
            wizard._ask_tenant(plan, _quiet)
        self.assertEqual(plan.tenant, "kageho")

    def test_force_is_only_asked_for_an_existing_tenant(self) -> None:
        plan = ImportPlan(tenant="kageho")
        with mock.patch.object(wizard, "_known_tenants", return_value=["other"]):
            with mock.patch.object(wizard, "_q_confirm") as confirm:
                wizard._ask_force(plan, _quiet)
        confirm.assert_not_called()
        self.assertFalse(plan.force)

    def test_force_is_asked_and_recorded_for_an_existing_tenant(self) -> None:
        plan = ImportPlan(tenant="kageho")
        with (
            mock.patch.object(wizard, "_known_tenants", return_value=["kageho"]),
            mock.patch.object(wizard, "_q_confirm", return_value=True),
        ):
            wizard._ask_force(plan, _quiet)
        self.assertTrue(plan.force)

    def test_workers_are_recorded_by_label(self) -> None:
        plan = ImportPlan()
        with mock.patch.object(
            wizard, "_q_checkbox", return_value=["Pebble worker", "Kimi worker"]
        ):
            wizard._ask_workers(plan, _quiet)
        self.assertTrue(plan.with_pebble)
        self.assertTrue(plan.with_kimi)
        self.assertFalse(plan.with_opencode)

    def test_mem0_is_not_offered_without_an_api_backed_store(self) -> None:
        plan = ImportPlan()
        with mock.patch.object(wizard, "_q_confirm") as confirm:
            wizard._ask_mem0(plan, _quiet, MappedAgent())
        confirm.assert_not_called()
        self.assertEqual(plan.mem0_api_base, "")

    def test_mem0_base_is_recorded_when_offered_and_accepted(self) -> None:
        plan = ImportPlan()
        mapped = MappedAgent(warnings=["mem0: keeps facts behind an API"])
        with (
            mock.patch.object(wizard, "_q_confirm", return_value=True),
            mock.patch.object(wizard, "_q_text", return_value="https://api.mem0.ai"),
        ):
            wizard._ask_mem0(plan, _quiet, mapped)
        self.assertEqual(plan.mem0_api_base, "https://api.mem0.ai")

    def test_copy_dirs_are_serialised_as_json(self) -> None:
        plan = ImportPlan()
        with (
            mock.patch.object(wizard, "_q_confirm", return_value=True),
            mock.patch.object(wizard, "_q_text", return_value="data, volumes/x ,"),
        ):
            wizard._ask_copy_dirs(plan, _quiet)
        self.assertEqual(json.loads(plan.copy_dirs), ["data", "volumes/x"])
        self.assertEqual(plan.copy_dir_list(), ["data", "volumes/x"])


class RunWizardTest(unittest.TestCase):
    def test_a_missing_source_stops_before_any_question(self) -> None:
        plan = ImportPlan(source="/definitely/not/here")
        with mock.patch.object(wizard, "_q_text", return_value="/definitely/not/here"):
            result = wizard.run_wizard(plan, out=lambda *_: None)
        self.assertFalse(result.validation.ok)
        self.assertFalse(result.confirmed)
        self.assertIn("not found", result.validation.errors[0])

    def test_plan_from_file_round_trips(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "plan.json"
            plan = ImportPlan(tenant="kageho", source="/srv/hermes", copy_dirs='["data"]')
            plan.to_json(path)
            loaded = wizard.plan_from_file(path)
        self.assertEqual(loaded.tenant, "kageho")
        self.assertEqual(loaded.copy_dir_list(), ["data"])


if __name__ == "__main__":
    unittest.main()
