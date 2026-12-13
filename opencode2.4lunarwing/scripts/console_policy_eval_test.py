#!/usr/bin/env python3
"""Regression checks for the built-image evaluation's fail-closed verdicts."""

import copy
import unittest

from console_policy_eval import (
    INSTRUCTION_CONTENT,
    INSTRUCTION_MARKER,
    ORGANIZATION,
    SKILL_MARKER,
    _automations_verdict,
    _console_instructions,
    _console_policy_verdict,
    _instruction_observed_label,
    _instruction_verdict_class,
    _integration_policy_verdict,
    _verdict,
)

PROVIDER = "tensorzero"
CONSOLE_SKILL = f"{SKILL_MARKER} skill://{SKILL_MARKER}/SKILL.md"
CONSOLE_INSTRUCTION_NOTICE = (
    f"New instructions apply from:\nInstructions from: {INSTRUCTION_MARKER}\n{INSTRUCTION_CONTENT}"
)


class IntegrationPolicyVerdictTests(unittest.TestCase):
    def setUp(self):
        self.baseline = {"providerIDs": ["tensorzero"], "websearchIDs": ["exa"]}
        self.control = {
            "consolePolicyDeniesIntegration": "*", "providerIDs": [], "websearchIDs": [],
            "consoleSkills": [CONSOLE_SKILL], "instructionNotices": [CONSOLE_INSTRUCTION_NOTICE],
        }
        self.guarded = {**self.baseline, "consolePolicyDeniesIntegration": "*"}

    def verdict(self):
        return _integration_policy_verdict(
            self.control, self.guarded, self.baseline, "tensorzero", "*",
        )[0]

    def test_guarded_catalogs_unchanged(self):
        self.assertEqual(self.verdict(), 0)

    def test_provider_specific_deny(self):
        for run in (self.control, self.guarded):
            run["consolePolicyDeniesIntegration"] = "tensorzero*"
        self.control["websearchIDs"] = ["exa"]
        self.assertEqual(_integration_policy_verdict(
            self.control, self.guarded, self.baseline, "tensorzero", "tensorzero*",
        )[0], 0)

    def test_regressed_policy_removes_provider(self):
        self.guarded["providerIDs"] = []
        self.assertEqual(self.verdict(), 1)

    def test_regressed_policy_removes_search(self):
        self.guarded["websearchIDs"] = []
        self.assertEqual(self.verdict(), 1)

    def test_wrong_statement_order_admits_console(self):
        self.guarded["consoleProviders"] = ["wi665-console-provider"]
        self.assertEqual(self.verdict(), 1)

    def test_vacuous_controls_are_inconclusive(self):
        for key, value in (("providerIDs", ["tensorzero"]), ("websearchIDs", ["exa"]),
                           ("consolePolicyDeniesIntegration", "")):
            with self.subTest(key=key):
                original = copy.deepcopy(self.control)
                self.control[key] = value
                self.assertEqual(self.verdict(), 2)
                self.control = original

    def test_empty_baseline_is_inconclusive(self):
        self.baseline["websearchIDs"] = []
        self.assertEqual(self.verdict(), 2)

    def test_control_without_instruction_is_inconclusive(self):
        self.control["instructionNotices"] = []
        self.assertEqual(self.verdict(), 2)

    def test_control_without_skill_is_inconclusive(self):
        self.control["consoleSkills"] = []
        self.assertEqual(self.verdict(), 2)


def _console_deny_document() -> list[dict]:
    """Run 7's Console document, withheld to its policies (ARM-3)."""
    return [{
        "policies": [
            {"action": "provider.use", "resource": PROVIDER, "effect": "deny"},
            {"action": "tool.use", "resource": "shell:wi745-console-policy *", "effect": "deny"},
        ],
    }]


class ToolPermissionVerdictTests(unittest.TestCase):
    def setUp(self):
        self.control = {
            "consoleToolEffect": "deny", "providerIDs": [],
            "consoleSkills": [CONSOLE_SKILL], "instructionNotices": [CONSOLE_INSTRUCTION_NOTICE],
        }
        self.baseline = {"providerIDs": ["tensorzero"]}
        self.guarded = {
            "consolePolicyDeniesProvider": "tensorzero", "providerIDs": ["tensorzero"],
            "consoleToolEffect": "allow", "consoleToolAskEffect": "ask",
            "consoleToolDenyEffect": "deny",
            "policyDocumentObserved": True,
            "integrationDocuments": _console_deny_document(),
        }

    def verdict(self):
        return _console_policy_verdict(self.control, self.baseline, self.guarded, "tensorzero")[0]

    def test_ordinary_permissions_preserved(self):
        self.assertEqual(self.verdict(), 0)

    def test_lifting_ordinary_deny_fails(self):
        self.guarded["consoleToolDenyEffect"] = "allow"
        self.assertEqual(self.verdict(), 1)

    def test_lifting_ask_fails(self):
        self.guarded["consoleToolAskEffect"] = "allow"
        self.assertEqual(self.verdict(), 1)

    def test_console_document_missing_from_guarded_run_is_inconclusive(self):
        # Without the policies-only copy, a listed provider and `allow` are what
        # an ineffective reload produces, not neutralization (ARM-3).
        self.guarded["integrationDocuments"] = []
        self.assertEqual(self.verdict(), 2)

    def test_unobserved_policy_document_is_inconclusive(self):
        self.guarded["policyDocumentObserved"] = False
        self.assertEqual(self.verdict(), 2)

    def test_console_document_without_tool_deny_is_inconclusive(self):
        self.guarded["integrationDocuments"] = [{
            "policies": [{"action": "provider.use", "resource": PROVIDER, "effect": "deny"}],
        }]
        self.assertEqual(self.verdict(), 2)

    def test_control_without_instruction_is_inconclusive(self):
        self.control["instructionNotices"] = []
        self.assertEqual(self.verdict(), 2)


class AutomationVerdictTests(unittest.TestCase):
    def setUp(self):
        self.run = {
            "automationDocuments": [
                {"path": "/eval/workdir/opencode2.json", "automations": False},
                {"path": "/eval/workdir/opencode.json", "automations": True},
                {"path": "/etc/opencode/opencode.json", "automations": False},
            ],
            "effectiveAutomations": False,
        }

    def test_managed_false_outranks_project_true(self):
        self.assertEqual(_automations_verdict(self.run)[0], 0)

    def test_project_reenable_fails(self):
        self.run["effectiveAutomations"] = True
        self.assertEqual(_automations_verdict(self.run)[0], 1)

    def test_missing_managed_pin_fails_even_when_effective_false(self):
        self.run["automationDocuments"].pop()
        self.assertEqual(_automations_verdict(self.run)[0], 1)

    def test_missing_project_probe_is_inconclusive(self):
        del self.run["automationDocuments"][1]
        self.assertEqual(_automations_verdict(self.run)[0], 2)


class InstructionObservationTests(unittest.TestCase):
    """WI#996: the Console instruction is observed through instruction discovery."""

    def test_marker_and_content_are_required(self):
        self.assertEqual(_console_instructions({"instructionNotices": [CONSOLE_INSTRUCTION_NOTICE]}), [
            CONSOLE_INSTRUCTION_NOTICE,
        ])
        self.assertEqual(
            _console_instructions({"instructionNotices": [f"Instructions from: {INSTRUCTION_MARKER}"]}),
            [],
        )
        self.assertEqual(
            _console_instructions({"instructionNotices": [f"Instructions from: local\n{INSTRUCTION_CONTENT}"]}),
            [],
        )

    def test_non_list_notices_are_ignored(self):
        self.assertEqual(_console_instructions({"instructionNotices": None}), [])


class InstructionVerdictClassTests(unittest.TestCase):
    """WI#1164: the control's instruction silence is named, not just exit 2."""

    def test_every_control_observing_passes(self):
        runs = _complete_runs()
        self.assertEqual(_instruction_verdict_class(runs), "PASS")

    def test_no_control_observing_is_harness_inconclusive(self):
        runs = _complete_runs()
        for name in runs:
            if name.endswith("control"):
                runs[name]["instructionNotices"] = []
        self.assertEqual(_instruction_verdict_class(runs), "HARNESS-INCONCLUSIVE")

    def test_one_silent_control_is_partial(self):
        runs = _complete_runs()
        runs["control"]["instructionNotices"] = []
        self.assertEqual(_instruction_verdict_class(runs), "PARTIAL (4/5 controls)")

    def test_guarded_runs_are_not_counted_as_controls(self):
        runs = _complete_runs()
        runs["guarded"]["instructionNotices"] = [CONSOLE_INSTRUCTION_NOTICE]
        self.assertEqual(_instruction_verdict_class(runs), "PASS")

    def test_class_line_is_emitted(self):
        lines = _verdict(_complete_runs(), PROVIDER)[1]
        self.assertTrue(any(line.startswith("INSTRUCTION CONTROL: PASS") for line in lines))

    def test_silent_control_reports_the_harness_limit(self):
        runs = _complete_runs()
        for name in runs:
            if name.endswith("control"):
                runs[name]["instructionNotices"] = []
        status, lines = _verdict(runs, PROVIDER)
        self.assertEqual(status, 2)
        self.assertTrue(any("instruction half:" in line for line in lines))
        self.assertTrue(
            any(line.startswith("INSTRUCTION CONTROL: HARNESS-INCONCLUSIVE") for line in lines)
        )

    def test_one_silent_control_still_reports_the_class(self):
        runs = _complete_runs()
        runs["control"]["instructionNotices"] = []
        status, lines = _verdict(runs, PROVIDER)
        self.assertEqual(status, 2)
        self.assertTrue(
            any(line.startswith("INSTRUCTION CONTROL: PARTIAL (4/5 controls)") for line in lines)
        )

    def test_observed_latency_is_reported(self):
        self.assertEqual(_instruction_observed_label({"instructionObservedMs": 1234}), "1234ms")
        self.assertEqual(_instruction_observed_label({"instructionObservedMs": None}), "none")
        self.assertEqual(_instruction_observed_label({}), "none")
        # A bool is not a latency: a stray `true` must not read as 1 ms.
        self.assertEqual(_instruction_observed_label({"instructionObservedMs": True}), "none")


def _complete_runs() -> dict[str, dict]:
    """A run set the driver passes: every control observes both kinds of
    Console content and every guarded run observes neither."""
    def guarded(**overrides):
        run = {
            "ok": True,
            "managedPolicyPresent": True,
            "consoleRequests": ["GET /api/v2/config"],
            "consoleSkills": [],
            "instructionNotices": [],
            "baselineObserved": True,
            "consoleProviders": [],
            "consoleMcpServers": [],
            "providerIDs": [PROVIDER],
            "websearchIDs": ["exa"],
        }
        run.update(overrides)
        return run

    control = guarded(
        managedPolicyPresent=False,
        consoleSkills=[CONSOLE_SKILL],
        instructionNotices=[CONSOLE_INSTRUCTION_NOTICE],
        consoleProviders=["wi665-console-provider"],
        consoleMcpServers=["wi665-console-mcp"],
        integrationDocuments=[{"providers": {"wi665-console-provider": {}}, "mcp": {"servers": {}}}],
    )
    runs = {
        "control": control,
        "guarded": guarded(integrationDocuments=[{"policies": []}]),
        "project_allow": guarded(
            automationDocuments=[
                {"path": "/eval/workdir/opencode2.json", "automations": False},
                {"path": "/eval/workdir/opencode.json", "automations": True},
                {"path": "/etc/opencode/opencode.json", "automations": False},
            ],
            effectiveAutomations=False,
        ),
        "organization_control": guarded(
            credentialOrganization=ORGANIZATION,
            consoleSkills=[CONSOLE_SKILL],
            instructionNotices=[CONSOLE_INSTRUCTION_NOTICE],
            consoleProviders=["wi665-console-provider"],
            consoleMcpServers=["wi665-console-mcp"],
        ),
        "organization_guarded": guarded(credentialOrganization=ORGANIZATION),
        "console_policy_control": guarded(
            managedPolicyPresent=False,
            consoleToolEffect="deny",
            providerIDs=[],
            consoleSkills=[CONSOLE_SKILL],
            instructionNotices=[CONSOLE_INSTRUCTION_NOTICE],
        ),
        "console_policy": guarded(
            consolePolicyDeniesProvider=PROVIDER,
            consoleToolEffect="allow",
            consoleToolAskEffect="ask",
            consoleToolDenyEffect="deny",
            policyDocumentObserved=True,
            integrationDocuments=_console_deny_document(),
        ),
        "integration_all_control": guarded(
            managedPolicyPresent=False,
            consolePolicyDeniesIntegration="*", providerIDs=[], websearchIDs=[],
            consoleSkills=[CONSOLE_SKILL], instructionNotices=[CONSOLE_INSTRUCTION_NOTICE],
        ),
        "integration_all": guarded(consolePolicyDeniesIntegration="*"),
        "integration_provider_control": guarded(
            managedPolicyPresent=False,
            consolePolicyDeniesIntegration=f"{PROVIDER}*", providerIDs=[], websearchIDs=[],
            consoleSkills=[CONSOLE_SKILL], instructionNotices=[CONSOLE_INSTRUCTION_NOTICE],
        ),
        "integration_provider": guarded(consolePolicyDeniesIntegration=f"{PROVIDER}*"),
    }
    return runs


class VerdictTests(unittest.TestCase):
    """WI#996: strict PASS/INCONCLUSIVE/FAIL over both observed surfaces."""

    def test_control_observing_skill_and_instruction_passes(self):
        self.assertEqual(_verdict(_complete_runs(), PROVIDER)[0], 0)

    def test_guarded_instruction_fails(self):
        runs = _complete_runs()
        runs["guarded"]["instructionNotices"] = [CONSOLE_INSTRUCTION_NOTICE]
        self.assertEqual(_verdict(runs, PROVIDER)[0], 1)

    def test_guarded_skill_fails(self):
        runs = _complete_runs()
        runs["guarded"]["consoleSkills"] = [CONSOLE_SKILL]
        self.assertEqual(_verdict(runs, PROVIDER)[0], 1)

    def test_every_guarded_run_is_checked_for_instructions(self):
        for name in (
            "project_allow",
            "organization_guarded",
            "console_policy",
            "integration_all",
            "integration_provider",
        ):
            with self.subTest(run=name):
                runs = _complete_runs()
                runs[name]["instructionNotices"] = [CONSOLE_INSTRUCTION_NOTICE]
                self.assertEqual(_verdict(runs, PROVIDER)[0], 1)

    def test_control_without_instruction_is_inconclusive(self):
        runs = _complete_runs()
        runs["control"]["instructionNotices"] = []
        self.assertEqual(_verdict(runs, PROVIDER)[0], 2)

    def test_control_without_skill_is_inconclusive(self):
        runs = _complete_runs()
        runs["control"]["consoleSkills"] = []
        self.assertEqual(_verdict(runs, PROVIDER)[0], 2)

    def test_organization_control_without_instruction_is_inconclusive(self):
        runs = _complete_runs()
        runs["organization_control"]["instructionNotices"] = []
        self.assertEqual(_verdict(runs, PROVIDER)[0], 2)

    def test_policy_control_without_instruction_is_inconclusive(self):
        for name in ("console_policy_control", "integration_all_control", "integration_provider_control"):
            with self.subTest(run=name):
                runs = _complete_runs()
                runs[name]["instructionNotices"] = []
                self.assertEqual(_verdict(runs, PROVIDER)[0], 2)

    def test_unrelated_instruction_notice_does_not_hide_a_leak(self):
        # ARM-5: counting only when every notice matches would fail open.
        runs = _complete_runs()
        runs["guarded"]["instructionNotices"] = ["Unrelated instructions.", CONSOLE_INSTRUCTION_NOTICE]
        self.assertEqual(_verdict(runs, PROVIDER)[0], 1)

    def test_console_policy_run_without_document_is_inconclusive(self):
        runs = _complete_runs()
        runs["console_policy"]["integrationDocuments"] = []
        self.assertEqual(_verdict(runs, PROVIDER)[0], 2)

    def test_missing_baseline_is_inconclusive(self):
        runs = _complete_runs()
        runs["guarded"]["baselineObserved"] = False
        self.assertEqual(_verdict(runs, PROVIDER)[0], 2)

    def test_missing_baseline_does_not_hide_a_leak(self):
        runs = _complete_runs()
        runs["project_allow"]["baselineObserved"] = False
        runs["guarded"]["instructionNotices"] = [CONSOLE_INSTRUCTION_NOTICE]
        self.assertEqual(_verdict(runs, PROVIDER)[0], 1)


if __name__ == "__main__":
    unittest.main()
