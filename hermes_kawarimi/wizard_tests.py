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

from hermes_kawarimi import cli, loader, mem0_api, wizard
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

    def test_host_hint_offers_read_without_selecting_endpoint(self) -> None:
        home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        (home / ".env").write_text("MEM0_HOST=https://untrusted.example")
        plan = ImportPlan(source=str(home))
        with mock.patch.object(wizard, "_q_confirm", return_value=False) as confirm:
            wizard._ask_mem0(plan, _quiet)
        confirm.assert_called_once()
        self.assertFalse(plan.mem0_api_base)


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

    def test_exhausted_stdin_cancels_text(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.print"),
            mock.patch("builtins.input", side_effect=EOFError),
            self.assertRaises(EOFError),
        ):
            wizard._q_text("label", default="fallback")

    def test_exhausted_stdin_never_confirms_a_default(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.print"),
            mock.patch("builtins.input", side_effect=EOFError),
            self.assertRaises(EOFError),
        ):
            wizard._q_confirm("label", default=True)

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
        with (
            mock.patch.object(wizard, "_known_tenants", return_value=["other"]),
            mock.patch.object(wizard, "_q_confirm") as confirm,
        ):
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
        plan = ImportPlan(source=self.enterContext(tempfile.TemporaryDirectory()))
        with mock.patch.object(wizard, "_q_confirm") as confirm:
            wizard._ask_mem0(plan, _quiet)
        confirm.assert_not_called()
        self.assertEqual(plan.mem0_api_base, "")

    def test_mem0_base_is_recorded_when_offered_and_accepted(self) -> None:
        plan = ImportPlan(source=self.enterContext(tempfile.TemporaryDirectory()))
        (Path(plan.source) / "mem0.json").write_text('{"mode": "platform"}')
        with (
            mock.patch.object(wizard, "_q_confirm", return_value=True),
            mock.patch.object(wizard, "_q_text", return_value="https://api.mem0.ai"),
        ):
            wizard._ask_mem0(plan, _quiet)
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


class DatabaseBackendTest(unittest.TestCase):
    def test_a_valid_plan_passes_for_each_backend(self) -> None:
        for backend in ("", "postgres", "libsql-local"):
            with self.subTest(backend=backend):
                errors = wizard.validate_plan(
                    ImportPlan(tenant="kageho", database_backend=backend),
                    existing_tenants=[],
                )
                self.assertEqual(errors, [])

    def test_an_unprovisionable_backend_is_refused(self) -> None:
        errors = wizard.validate_plan(
            ImportPlan(tenant="kageho", database_backend="libsql-remote"),
            existing_tenants=[],
        )
        self.assertIn("unsupported database backend", errors[0])

    def test_the_answer_is_recorded(self) -> None:
        plan = ImportPlan(tenant="kageho")
        with mock.patch.object(wizard, "_q_select", return_value="libsql-local") as select:
            wizard._ask_database_backend(plan, _quiet)
        self.assertEqual(plan.database_backend, "libsql-local")
        self.assertEqual(select.call_args.args[2], "postgres")

    def test_an_unknown_saved_backend_falls_back_to_postgres(self) -> None:
        plan = ImportPlan(tenant="kageho", database_backend="mysql")
        with mock.patch.object(wizard, "_q_select", return_value="postgres") as select:
            wizard._ask_database_backend(plan, _quiet)
        self.assertEqual(select.call_args.args[2], "postgres")

    def test_the_select_fallback_keeps_the_default_on_a_blank_answer(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.input", return_value=""),
            mock.patch("builtins.print"),
        ):
            self.assertEqual(
                wizard._q_select("backend", ["postgres", "libsql-local"], "postgres"),
                "postgres",
            )

    def test_the_select_fallback_accepts_a_number(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.input", return_value="2"),
            mock.patch("builtins.print"),
        ):
            self.assertEqual(
                wizard._q_select("backend", ["postgres", "libsql-local"], "postgres"),
                "libsql-local",
            )

    def test_the_select_fallback_ignores_an_unknown_answer(self) -> None:
        with (
            mock.patch.object(wizard, "_interactive", return_value=False),
            mock.patch("builtins.input", return_value="mysql"),
            mock.patch("builtins.print"),
        ):
            self.assertEqual(
                wizard._q_select("backend", ["postgres", "libsql-local"], "postgres"),
                "postgres",
            )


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


class WizardCliTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        (self.home / "SOUL.md").write_text("hello")
        self.save = self.home / "plan.json"
        self.lines = []
        self.argv = ["wizard", "--source", str(self.home), "--tenant", "kageho"]
        self.enterContext(mock.patch.object(wizard, "_interactive", return_value=False))
        self.enterContext(mock.patch.object(wizard, "_known_tenants", return_value=[]))
        self.enterContext(mock.patch.object(cli, "out", side_effect=self.lines.append))
        self.enterContext(mock.patch("builtins.print"))
        self.preflight = self.enterContext(mock.patch.object(loader, "preflight"))
        self.run_import = self.enterContext(
            mock.patch.object(loader, "run_import", return_value=loader.ImportResult())
        )

    def invoke(self, args=(), answers=None):
        choices = answers or {}

        def answer(prompt):
            for key, value in choices.items():
                if prompt.startswith(key):
                    if value is EOFError:
                        raise EOFError
                    return value
            return ""

        with mock.patch("builtins.input", side_effect=answer):
            return cli.main([*self.argv, *args])

    def test_apply_uses_confirmed_mapping_and_all_selected_roots(self) -> None:
        for name in ("workspace", "extra"):
            (self.home / name).mkdir()
            (self.home / name / name).write_text("data")
        (self.home / "mem0.json").write_text(json.dumps({
            "mode": "platform", "api_key": "private-key", "user_id": "u"
        }))
        data = {"results": [{"id": "m1", "memory": "coffee"}], "count": 1, "next": None}
        answers = {"Read an API": "yes", "Mem0 API base": "https://api.mem0.ai", "Confirm:": "y"}
        with mock.patch.object(mem0_api, "_request", return_value=data) as request:
            code = self.invoke(["--apply", "--copy-dir", "extra", "--start", "--with-kimi",
                                "--include-archived", "--force"], answers)
        self.assertEqual(code, 0)
        request.assert_called_once()
        self.run_import.assert_called_once()
        plan, mapped = self.run_import.call_args.args
        self.preflight.assert_called_once_with(plan)
        self.assertTrue(plan.apply and plan.start and plan.with_kimi and plan.include_archived and plan.force)
        self.assertEqual(plan.copy_dir_list(), ["extra"])
        self.assertEqual(plan.source, str(self.home))
        self.assertEqual(plan.tenant, "kageho")
        self.assertEqual(mapped.provider_facts, {"mem0": 1})
        self.assertIn("coffee", [d.content for d in mapped.memory_docs])
        report = "\n".join(self.lines)
        for name in ("workspace", "extra"):
            self.assertIn(str(self.home / name), report)
        self.assertNotIn("private-key", report)
        self.assertNotIn("DRY RUN", report)

    def test_dry_run_and_resume_do_not_authorize_writes_or_reads(self) -> None:
        (self.home / "extra").mkdir()
        ImportPlan(source=str(self.home), tenant="kageho", apply=True, with_pebble=True,
                   mem0_api_base="https://api.mem0.ai", copy_dirs='["extra"]').to_json(self.save)
        self.argv = ["wizard", "--resume", str(self.save)]
        with mock.patch.object(mem0_api, "read_mem0_api") as read:
            self.assertEqual(self.invoke(), 0)
        read.assert_not_called()
        report = "\n".join(self.lines)
        self.assertIn("DRY RUN", report)
        self.assertIn("with_pebble: true", report)
        self.assertIn(str(self.home / "extra"), report)
        self.assertIn('mem0_api_base: ""', report)
        self.preflight.assert_not_called()
        self.run_import.assert_not_called()

    def test_eof_or_decline_cannot_apply_or_save(self) -> None:
        for choices, expected in (({"> ": EOFError}, 130), ({"Confirm:": "no"}, 0)):
            self.assertEqual(self.invoke(["--apply", "--save", str(self.save)], choices), expected)
            self.assertFalse(self.save.exists())
        self.assertIn("Cancelled", "\n".join(self.lines))
        self.preflight.assert_not_called()
        self.run_import.assert_not_called()

    def test_noninteractive_resume_needs_fresh_apply_and_endpoint_flags(self) -> None:
        (self.home / "mem0.json").write_text('{"api_key":"test-key","user_id":"u"}')
        ImportPlan(
            source=str(self.home), tenant="kageho", apply=True, mem0_api_base="https://saved.example"
        ).to_json(self.save)
        self.argv = ["import", "--resume", str(self.save)]
        with mock.patch.object(mem0_api, "_request", return_value={"results": [], "count": 0}) as request:
            self.assertEqual(self.invoke(), 0)
            request.assert_not_called()
            self.run_import.assert_not_called()
            self.assertEqual(self.invoke(["--apply", "--mem0-api-base", "https://selected.example"]), 0)
            request.assert_called_once()
            self.assertEqual(request.call_args.args[0].base_url, "https://selected.example")
            self.run_import.assert_called_once()

    def test_credential_bearing_endpoints_are_rejected_before_display_or_save(self) -> None:
        for flag in ("--mem0-api-base", "--tensorzero-url"):
            with self.subTest(flag=flag):
                code = self.invoke([flag, "https://user:private-key@host", "--save", str(self.save)])
                self.assertEqual(code, 2)
                self.assertNotIn("private-key", "\n".join(self.lines))
                self.assertFalse(self.save.exists())
        self.run_import.assert_not_called()

    def test_confirmed_save_is_reported_without_applying(self) -> None:
        self.assertEqual(self.invoke(["--save", str(self.save)], {"Confirm:": "y"}), 0)
        self.assertEqual(ImportPlan.from_json(self.save).tenant, "kageho")
        self.assertIn("saved import plan", "\n".join(self.lines))
        self.assertNotIn("Nothing written", "\n".join(self.lines))
        self.run_import.assert_not_called()

    def test_plain_preview_includes_extra_root_and_invalid_root_prevents_apply(self) -> None:
        (self.home / "extra").mkdir()
        self.argv[0] = "import"
        self.assertEqual(self.invoke(["--copy-dir", "extra"]), 0)
        self.assertIn(str(self.home / "extra"), "\n".join(self.lines))
        self.assertEqual(self.invoke(["--apply", "--copy-dir", "missing"]), 2)
        self.preflight.assert_not_called()


if __name__ == "__main__":
    unittest.main()
