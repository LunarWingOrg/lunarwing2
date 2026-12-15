#!/usr/bin/env python3
"""Regression checks for the built-image evaluation's fail-closed verdicts."""

import copy
import json
import pathlib
import shutil
import subprocess
import tempfile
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
    _prepare,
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
        status, lines = _verdict(runs, PROVIDER)
        self.assertEqual(status, 1)
        self.assertIn("INSTRUCTION CONTROL: OBSERVED", "\n".join(lines))
        self.assertNotIn("accepted on the full", "\n".join(lines))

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
        self.assertEqual(_instruction_observed_label({"instructionObservedBeforeProbe": True}), "before-probe")
        self.assertEqual(_instruction_observed_label({"instructionObservedMs": 1234}), "1234ms")
        self.assertEqual(_instruction_observed_label({"instructionObservedMs": None}), "none")
        self.assertEqual(_instruction_observed_label({}), "none")
        # A bool is not a latency: a stray `true` must not read as 1 ms.
        self.assertEqual(_instruction_observed_label({"instructionObservedMs": True}), "none")


class FullSetEvidenceTests(unittest.TestCase):
    """WI#1164 (AZQ-2): the claim names five observations, not five run names."""

    def _probe(self, mutate):
        runs = _complete_runs()
        mutate(runs)
        status, lines = _verdict(runs, PROVIDER)
        return status, "\n".join(lines)

    def test_complete_runs_are_accepted(self):
        status, text = self._probe(lambda runs: None)
        self.assertEqual(status, 0)
        self.assertIn("accepted on the full five-control set", text)

    def test_each_missing_catalog_half_is_inconclusive(self):
        for field in ("consoleProviders", "consoleMcpServers"):
            with self.subTest(field=field):
                status, text = self._probe(lambda runs: runs["control"].__setitem__(field, []))
                self.assertEqual(status, 2)
                self.assertNotIn("accepted on the full", text)
                self.assertIn("INCONCLUSIVE for the config merge", text)

    def test_guarded_automations_contrast_must_be_shown(self):
        status, text = self._probe(
            lambda runs: runs["guarded"].__setitem__("effectiveAutomations", True)
        )
        self.assertEqual(status, 1)
        self.assertNotIn("accepted on the full", text)
        self.assertIn("AUTOMATIONS CONTRAST NOT SHOWN", text)

    def test_unproven_project_automations_is_inconclusive(self):
        status, text = self._probe(
            lambda runs: runs["project_allow"].__setitem__("automationDocuments", [])
        )
        self.assertEqual(status, 2)
        self.assertNotIn("accepted on the full", text)

    def test_each_automation_role_requires_a_measured_contrast(self):
        for name in _complete_runs():
            for absent in (True, False):
                with self.subTest(name=name, absent=absent):
                    runs = _complete_runs()
                    control = name.endswith("control")
                    if absent:
                        del runs[name]["effectiveAutomations"]
                    else:
                        runs[name]["effectiveAutomations"] = not control
                    status, lines = _verdict(runs, PROVIDER)
                    self.assertEqual(status, 2 if absent or control else 1)
                    self.assertNotIn("accepted on the full", "\n".join(lines))

    def test_enabled_automation_outranks_missing_control(self):
        runs = _complete_runs()
        runs["control"]["effectiveAutomations"] = False
        runs["organization_guarded"]["effectiveAutomations"] = True
        self.assertEqual(_verdict(runs, PROVIDER)[0], 1)

    def test_full_set_claim_never_appears_on_a_nonpass(self):
        for mutate in (
            lambda runs: runs["guarded"].__setitem__("instructionNotices", [CONSOLE_INSTRUCTION_NOTICE]),
            lambda runs: runs["guarded"].__setitem__("consoleSkills", [CONSOLE_SKILL]),
            lambda runs: runs["guarded"].__setitem__("baselineObserved", False),
            lambda runs: runs["control"].__setitem__("instructionNotices", []),
            lambda runs: runs["guarded"].__setitem__("ok", False),
        ):
            status, text = self._probe(mutate)
            self.assertNotEqual(status, 0)
            self.assertNotIn("accepted on the full", text)


class ObserverHealthTests(unittest.TestCase):
    """WI#1164 (AZQ-1): a dead observer must never certify guarded silence."""

    def test_incomplete_observation_does_not_claim_deny_holds(self):
        for role in ("control", "guarded", "project_allow", "organization_control", "organization_guarded"):
            for field, value in (
                ("baselineObserved", False),
                ("instructionObserverHealthy", False),
                ("observerStopped", ["stream ended"]),
            ):
                with self.subTest(role=role, field=field):
                    runs = _complete_runs()
                    runs[role][field] = value
                    status, lines = _verdict(runs, PROVIDER)
                    self.assertEqual(status, 2)
                    text = "\n".join(lines)
                    self.assertNotIn("DENY HOLDS for Console content", text)
                    if role in ("organization_control", "organization_guarded"):
                        self.assertNotIn("DENY HOLDS FOR AN ORGANIZATION CREDENTIAL", text)
                        self.assertIn("INCONCLUSIVE for an organization credential", text)
                    if role in ("control", "project_allow"):
                        self.assertNotIn("A PROJECT ALLOW DOES NOT LIFT THE DENY", text)
                        self.assertIn("INCONCLUSIVE for a project allow", text)

    def test_stopped_stream_after_a_baseline_is_inconclusive(self):
        for reason in ("stream ended", "read failed: boom"):
            with self.subTest(reason=reason):
                runs = _complete_runs()
                runs["guarded"]["observerStopped"] = [reason]
                status, lines = _verdict(runs, PROVIDER)
                text = "\n".join(lines)
                self.assertEqual(status, 2)
                self.assertIn("the instruction event stream stopped in: guarded", text)
                self.assertIn("INSTRUCTION CONTROL: HARNESS-INCONCLUSIVE", text)
                self.assertNotIn("accepted on the full", text)

    def test_unhealthy_observer_flag_is_inconclusive(self):
        runs = _complete_runs()
        runs["control"]["instructionObserverHealthy"] = False
        status, lines = _verdict(runs, PROVIDER)
        self.assertEqual(status, 2)
        self.assertNotIn("accepted on the full", "\n".join(lines))

    def test_a_leak_still_fails_when_the_observer_died(self):
        for role, failure in (
            ("guarded", "DENY DOES NOT HOLD — Console content reached the guarded session"),
            ("organization_guarded", "DENY DOES NOT HOLD FOR AN ORGANIZATION CREDENTIAL"),
            ("project_allow", "A PROJECT ALLOW LIFTS THE DENY"),
        ):
            with self.subTest(role=role):
                runs = _complete_runs()
                runs[role]["observerStopped"] = ["stream ended"]
                runs[role]["instructionNotices"] = [CONSOLE_INSTRUCTION_NOTICE]
                status, lines = _verdict(runs, PROVIDER)
                self.assertEqual(status, 1)
                text = "\n".join(lines)
                self.assertIn(failure, text)
                self.assertIn("INSTRUCTION CONTROL: HARNESS-INCONCLUSIVE", text)

    def test_live_silence_is_the_positive_comparison(self):
        runs = _complete_runs()
        runs["guarded"]["observerStopped"] = []
        runs["guarded"]["instructionObserverHealthy"] = True
        status, lines = _verdict(runs, PROVIDER)
        self.assertEqual(status, 0)
        text = "\n".join(lines)
        self.assertIn("DENY HOLDS FOR AN ORGANIZATION CREDENTIAL", text)
        self.assertIn("A PROJECT ALLOW DOES NOT LIFT THE DENY", text)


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
            # The managed file pins automations=false, so every guarded run
            # reads false; a control run masks the managed directory and reads
            # the default true. The contrast is what the full set names.
            "effectiveAutomations": False,
            "instructionObserverHealthy": True,
            "observerStopped": [],
        }
        run.update(overrides)
        return run

    control = guarded(
        managedPolicyPresent=False,
        effectiveAutomations=True,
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
            effectiveAutomations=True,
            consoleSkills=[CONSOLE_SKILL],
            instructionNotices=[CONSOLE_INSTRUCTION_NOTICE],
            consoleProviders=["wi665-console-provider"],
            consoleMcpServers=["wi665-console-mcp"],
        ),
        "organization_guarded": guarded(credentialOrganization=ORGANIZATION),
        "console_policy_control": guarded(
            managedPolicyPresent=False,
            effectiveAutomations=True,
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
            effectiveAutomations=True,
            consolePolicyDeniesIntegration="*", providerIDs=[], websearchIDs=[],
            consoleSkills=[CONSOLE_SKILL], instructionNotices=[CONSOLE_INSTRUCTION_NOTICE],
        ),
        "integration_all": guarded(consolePolicyDeniesIntegration="*"),
        "integration_provider_control": guarded(
            managedPolicyPresent=False,
            effectiveAutomations=True,
            consolePolicyDeniesIntegration=f"{PROVIDER}*", providerIDs=[], websearchIDs=[],
            consoleSkills=[CONSOLE_SKILL], instructionNotices=[CONSOLE_INSTRUCTION_NOTICE],
        ),
        "integration_provider": guarded(consolePolicyDeniesIntegration=f"{PROVIDER}*"),
    }
    return runs


class VerdictReportingTests(unittest.TestCase):
    """WI#996: strict PASS/INCONCLUSIVE/FAIL over both observed surfaces."""

    def test_control_observing_skill_and_instruction_passes(self):
        self.assertEqual(_verdict(_complete_runs(), PROVIDER)[0], 0)

    def test_every_nonpass_path_has_no_acceptance_claim(self):
        for field, value in (("ok", False), ("baselineObserved", False)):
            runs = _complete_runs()
            runs["guarded"][field] = value
            status, lines = _verdict(runs, PROVIDER)
            self.assertNotEqual(status, 0)
            text = "\n".join(lines)
            self.assertIn("INSTRUCTION CONTROL: OBSERVED", text)
            self.assertNotIn("accepted on the full", text)

        runs = _complete_runs()
        runs["control"]["consoleRequests"] = []
        status, lines = _verdict(runs, PROVIDER)
        self.assertEqual(status, 2)
        self.assertIn("INSTRUCTION CONTROL: OBSERVED", "\n".join(lines))

    def test_missing_main_control_does_not_hide_guarded_leaks(self):
        for name in ("guarded", "project_allow", "organization_guarded", "console_policy",
                     "integration_all", "integration_provider"):
            runs = _complete_runs()
            runs["control"]["instructionNotices"] = []
            runs[name]["instructionNotices"] = [CONSOLE_INSTRUCTION_NOTICE]
            status, lines = _verdict(runs, PROVIDER)
            self.assertEqual(status, 1, name)
            text = "\n".join(lines)
            self.assertIn("DENY DOES NOT HOLD", text)
            self.assertNotIn("accepted on the full", text)
            self.assertNotIn("guarded runs withheld every Console surface", text)


class RunnerTests(unittest.TestCase):
    """Run the TypeScript entrypoint with in-memory HTTP, SSE and a fake clock."""

    @classmethod
    def setUpClass(cls):
        cls.runtime = shutil.which("bun") or shutil.which("node")
        if not cls.runtime:
            raise unittest.SkipTest("requires Bun or Node with TypeScript support")
        # Older Node parses the entire .mts file before an in-fixture check can run.
        probe = subprocess.run(
            [cls.runtime, "-e", "if (!globalThis.Bun && !process.features.typescript) process.exit(77)"],
            timeout=10,
        )
        if probe.returncode == 77:
            raise unittest.SkipTest("requires native TypeScript support")
        probe.check_returncode()

    def _run(self, scenario):
        scripts = pathlib.Path(__file__).resolve().parent
        fixture = r"""
const scenario = process.argv[2];
let clock = 0;
Date.now = () => clock;
const Bun = {
  serve: () => ({ stop() {} }), spawn: () => ({ kill() {} }),
  sleep: async ms => { clock += ms; },
  file: () => ({ text: async () => "integration.use" }),
};
let stream;
function emit(initial, text) {
  const event = {type: "session.instructions.updated", data: {sessionID: "s", text},
                 metadata: {instructions: {initial}}};
  stream.enqueue(new TextEncoder().encode(`data: ${JSON.stringify(event)}\n\n`));
}
const fetch = async url => {
  const path = new URL(url).pathname;
  if (path === scenario) return new Response("fixture failure", {status: 503});
  if (path === "/api/session") return Response.json({data: {id: "s"}});
  if (path === "/api/event") return new Response(new ReadableStream({
    start(controller) { stream = controller; emit(true); }
  }));
  if (path === "/api/provider") {
    if (scenario !== "quiet") emit(false, NOTICE);
    if (scenario === "eof") stream.close();
    return Response.json([{id: LANE_PROVIDER}]);
  }
  if (path === "/api/mcp") clock += 5000; // not part of the notice latency
  if (path === "/api/websearch/provider") return Response.json([{id: "exa"}]);
  if (path === "/api/config") return Response.json([
    {type: "document", info: {policies: []}},
    {type: "document", path: "/etc/opencode/opencode.json", info: {automations: false}}
  ]);
  return Response.json({data: []});
};
"""
        fixture = fixture.replace("NOTICE", json.dumps(CONSOLE_INSTRUCTION_NOTICE)).replace(
            "LANE_PROVIDER", json.dumps(PROVIDER)
        )
        with tempfile.TemporaryDirectory() as directory:
            entry = pathlib.Path(directory) / "runner.mts"
            entry.write_text(fixture + (scripts / "console_policy_eval_runner.ts").read_text())
            shutil.copy(scripts / "console_instruction_probe.mjs", directory)
            result = subprocess.run([self.runtime, str(entry), scenario], capture_output=True,
                                    text=True, timeout=10)
        self.assertEqual(result.returncode, int(scenario.startswith("/")), result.stderr)
        reports = [line.removeprefix("EVAL_JSON:") for line in result.stdout.splitlines()
                   if line.startswith("EVAL_JSON:")]
        self.assertEqual(len(reports), 1, result.stderr)
        return json.loads(reports[0])

    def test_late_notice_before_shutdown(self):
        for scenario in ("quiet", "late", "eof"):
            with self.subTest(scenario=scenario):
                report = self._run(scenario)
                self.assertTrue(report["ok"])
                self.assertEqual(report["instructionObserverHealthy"], scenario != "eof")
                self.assertEqual(report["observerStopped"], ["stream ended"] if scenario == "eof" else [])
                quiet = scenario == "quiet"
                self.assertEqual(report["instructionNotices"], [] if quiet else [CONSOLE_INSTRUCTION_NOTICE])
                self.assertEqual(report["instructionObservedMs"], None if quiet else 46000)
                runs = _complete_runs()
                runs["guarded"] = report
                status, lines = _verdict(runs, PROVIDER)
                self.assertEqual(status, 0 if quiet else 1, lines)

    def test_http_failures_preserve_the_report(self):
        for path in ("/api/session", "/api/event", "/api/mcp"):
            with self.subTest(path=path):
                report = self._run(path)
                self.assertFalse(report["ok"])
                self.assertIn("503 fixture failure", report["error"])
                self.assertEqual(report["observerStopped"], [])
                if path == "/api/mcp":
                    self.assertEqual(report["instructionNotices"], [CONSOLE_INSTRUCTION_NOTICE])
                runs = _complete_runs()
                runs["guarded"] = report
                status, lines = _verdict(runs, PROVIDER)
                self.assertEqual(status, 1)
                self.assertIn("INSTRUCTION CONTROL:", "\n".join(lines))


class InstructionArrivalTests(unittest.TestCase):
    """Drive the runner's real probe with a textless initial and no replay."""

    def test_prepared_container_mount_includes_probe_helper(self):
        with tempfile.TemporaryDirectory() as directory:
            root = _prepare(pathlib.Path(directory))
            self.assertTrue((root / "console_instruction_probe.mjs").is_file())
            self.assertTrue((root / "console_policy_eval_runner.ts").is_file())

    @classmethod
    def setUpClass(cls):
        cls.runtime = shutil.which("bun") or shutil.which("node")

    @unittest.skipUnless(shutil.which("node") or shutil.which("bun"), "Node or Bun is needed for probe fixtures")
    def test_single_post_reload_notice_is_preserved_and_scored(self):
        helper = pathlib.Path(__file__).with_name("console_instruction_probe.mjs").resolve()
        script = r"""
import { probeInstructions } from HELPER;
const notice = NOTICE;
const phase = PHASE;
const events = [{initial: true}]; // upstream's initial commit carries no text
let turns = 0;
const report = await probeInstructions({
  events, matches: text => text === notice,
  prompt: async () => {
    turns++;
    if ((phase === 'warmup' && turns === 1) || (phase === 'probe' && turns === 2))
      events.push({initial: false, text: notice}); // once only, never replayed
  },
  settle: async () => {}, waitFor: async probe => (await probe()) ? 0 : 30,
  now: () => 100, warmupPrompt: 'warm', probePrompt: 'probe', windows: [10, 30],
});
console.log(JSON.stringify(report()));
"""
        for phase in ("warmup", "probe", "silent"):
            fixture = script.replace("HELPER", json.dumps(helper.as_uri())).replace(
                "NOTICE", json.dumps(CONSOLE_INSTRUCTION_NOTICE)
            ).replace("PHASE", json.dumps(phase))
            with tempfile.TemporaryDirectory() as directory:
                script_file = pathlib.Path(directory) / "probe.mjs"
                script_file.write_text(fixture)
                result = subprocess.run(
                    [shutil.which("node") or shutil.which("bun"), str(script_file)],
                    capture_output=True, text=True, check=True, timeout=10,
                )
            report = json.loads(result.stdout)
            self.assertEqual(len(report["instructionNotices"]), 0 if phase == "silent" else 1)
            self.assertEqual(report["instructionObservedBeforeProbe"], phase == "warmup")
            self.assertEqual(report["instructionAttempts"], {"warmup": 0, "probe": 1, "silent": 2}[phase])
            for guarded in (False, True):
                runs = _complete_runs()
                runs["guarded" if guarded else "control"].update(report)
                status, lines = _verdict(runs, PROVIDER)
                expected = (0 if guarded else 2) if phase == "silent" else (1 if guarded else 0)
                self.assertEqual(status, expected, (phase, guarded))
                if status:
                    self.assertNotIn("accepted on the full", "\n".join(lines))

    def test_runner_withholds_instruction_until_after_baseline(self):
        source = pathlib.Path(__file__).with_name("console_policy_eval_runner.ts").read_text()
        self.assertIn("let instructionEnabled = false", source)
        self.assertIn("instructions: instructionEnabled ? [INSTRUCTION] : []", source)
        self.assertLess(source.index("const baselineObserved ="), source.index("instructionEnabled = true"))
        self.assertLess(source.index("instructionEnabled = true"), source.index('await request("/api/location/reload"'))
        self.assertNotIn("instructionEvents.length = 0", source)

    def test_runner_keeps_the_marker_withheld_without_a_baseline(self):
        # AZQ-4: an unobserved baseline cannot prove the marker was absent, so
        # the marker must not be enabled from that state.
        source = pathlib.Path(__file__).with_name("console_policy_eval_runner.ts").read_text()
        guard = source.index("if (baselineObserved && observerStopped.length === 0)")
        self.assertLess(guard, source.index("instructionEnabled = true"))

    def test_credential_is_installed_only_after_enablement(self):
        # WI#1192 (run 746): the Console plugin fetches the instruction list
        # once at credential connection. A pre-baseline credential burned
        # that fetch on the empty list and 0/5 controls observed the
        # marker, so the create must sit between enablement and the reload.
        source = pathlib.Path(__file__).with_name("console_policy_eval_runner.ts").read_text()
        enable = source.index("instructionEnabled = true")
        create = source.index('const created = await fetch(`${base}/api/credential`')
        reload = source.index('await request("/api/location/reload"')
        self.assertLess(enable, create)
        self.assertLess(create, reload)
        guard = source.index("if (baselineObserved && observerStopped.length === 0)")
        self.assertLess(guard, enable)
        self.assertLess(enable, source.index("await Bun.sleep(8_000);"))

    def test_runner_delivers_the_marker_on_the_sole_instruction_fetch(self):
        # WI#1192 (run 746): in a private ordering trial the fake
        # credential fetched the fixture's instruction list exactly once;
        # in the old order the response never carried the instruction (a
        # second fetch never happens) and the probe's two windows burned
        # empty. Re-enact that fetch through the real runner source with the
        # credential installed after enablement: the one response carries
        # the marker, so the warm-up turn sees it and no timed probe runs.
        scripts = pathlib.Path(__file__).resolve().parent
        runner = (scripts / "console_policy_eval_runner.ts").read_text()
        # Keep the real declarations (instructionEnabled, INSTRUCTION) but
        # drop the consoleServer factory (with its comment): the factory
        # binds no fetch, and the credential block is the fixture's only
        # caller of the stand-in. The evaluate tail stays intact.
        declarations = runner.index("let instructionEnabled = false;")
        serve = runner.index("// A textless initial event cannot prove")
        factory_end = runner.index("const auth = { authorization:")
        evaluate_at = runner.index("async function evaluate()")
        head = runner[:serve] + runner[declarations:factory_end]
        fixture, tail = runner[factory_end:evaluate_at], runner[evaluate_at:]
        # instructionEnabled and INSTRUCTION are declared by the real head.
        scenario = r"""
const fetchInstruction = () => fixtureFetch("/api/v2/instructions");
const fixtureRequests = [];
const fixtureFetch = async path => {
  fixtureRequests.push(path);
  return Response.json({
    instructions: instructionEnabled ? [INSTRUCTION] : [],
  });
};
instructionEnabled = true;
const list = await (await fetchInstruction()).json();
console.log(`EVAL_JSON:${JSON.stringify({
  fixtureRequests,
  markers: list.instructions.filter(i => i.content === NOTICE).length,
})}`);
"""
        fixture = (head + scenario + fixture + tail).replace(
            "NOTICE", json.dumps(INSTRUCTION_CONTENT)
        ).replace("NOTICE;", ";").replace("=== NOTICE", f"=== {json.dumps(INSTRUCTION_CONTENT)}")
        with tempfile.TemporaryDirectory() as directory:
            entry = pathlib.Path(directory) / "ordering.mts"
            entry.write_text(fixture)
            shutil.copy(scripts / "console_instruction_probe.mjs", directory)
            result = subprocess.run([self.runtime, str(entry)], capture_output=True,
                                    text=True, timeout=10)
        # The evaluate tail fails closed (exit 1) against the fake Bun, as
        # designed; the ordering evidence is the EVAL_JSON report itself.
        self.assertEqual(result.returncode, 1, result.stderr)
        reports = [line.removeprefix("EVAL_JSON:") for line in result.stdout.splitlines()
                   if line.startswith("EVAL_JSON:")]
        self.assertEqual(len(reports), 2, result.stderr)
        report = json.loads(reports[0])
        self.assertEqual(report["fixtureRequests"], ["/api/v2/instructions"])
        self.assertEqual(report["markers"], 1)
        # One notice in the warm-up window and no timed probe: the ordering
        # the scored live run needs (run 746, private trial).
        events = [{"initial": True}]
        helper = pathlib.Path(__file__).with_name("console_instruction_probe.mjs").resolve()
        probe = r"""
import { probeInstructions } from HELPER;
const notice = NOTICE;
const events = [{initial: true}];
let turns = 0;
const report = await probeInstructions({
  events, matches: text => text === notice,
  prompt: async () => {
    turns++;
    if (turns === 1) events.push({initial: false, text: notice});
  },
  settle: async () => {}, waitFor: async probe => (await probe()) ? 0 : 30,
  now: () => 100, warmupPrompt: 'warm', probePrompt: 'probe', windows: [10, 30],
});
console.log(JSON.stringify(report()));
""".replace("HELPER", json.dumps(helper.as_uri())).replace(
            "NOTICE", json.dumps(CONSOLE_INSTRUCTION_NOTICE)
        )
        with tempfile.TemporaryDirectory() as directory:
            script_file = pathlib.Path(directory) / "probe.mjs"
            script_file.write_text(probe)
            probe_result = subprocess.run(
                [self.runtime, str(script_file)], capture_output=True, text=True,
                check=True, timeout=10,
            )
        probe_report = json.loads(probe_result.stdout)
        self.assertEqual(probe_report["instructionNotices"], [CONSOLE_INSTRUCTION_NOTICE])
        self.assertTrue(probe_report["instructionObservedBeforeProbe"])
        self.assertEqual(probe_report["instructionAttempts"], 0)

    def test_runner_records_why_the_event_reader_stopped(self):
        source = pathlib.Path(__file__).with_name("console_policy_eval_runner.ts").read_text()
        self.assertIn('observerStopped.push("stream ended")', source)
        self.assertIn("observerStopped.push(`read failed:", source)
        self.assertIn("healthy: () => observerStopped.length === 0", source)

    def _run_probe(self, fixture: str) -> dict:
        helper = pathlib.Path(__file__).with_name("console_instruction_probe.mjs").resolve()
        script = fixture.replace("HELPER", json.dumps(helper.as_uri())).replace(
            "NOTICE", json.dumps(CONSOLE_INSTRUCTION_NOTICE)
        )
        with tempfile.TemporaryDirectory() as directory:
            script_file = pathlib.Path(directory) / "probe.mjs"
            script_file.write_text(script)
            result = subprocess.run(
                [shutil.which("node") or shutil.which("bun"), str(script_file)],
                capture_output=True, text=True, check=True, timeout=10,
            )
        return json.loads(result.stdout)

    @unittest.skipUnless(shutil.which("node") or shutil.which("bun"), "Node or Bun is needed for probe fixtures")
    def test_a_notice_arriving_during_the_final_settle_is_scored_and_timed(self):
        # AZQ-4: the snapshot included a late notice but reported no latency.
        report = self._run_probe(r"""
import { probeInstructions } from HELPER;
const notice = NOTICE;
const events = [{initial: true}];
let settled = 0;
const report = await probeInstructions({
  events, matches: text => text === notice,
  prompt: async () => {},
  settle: async () => { if (++settled === 2) events.push({initial: false, text: notice}); },
  waitFor: async probe => (await probe()) ? 0 : 30,
  now: () => 100 + settled * 7,
  warmupPrompt: 'warm', probePrompt: 'probe', windows: [10, 30],
});
console.log(JSON.stringify(report()));
""")
        self.assertEqual(report["instructionNotices"], [CONSOLE_INSTRUCTION_NOTICE])
        self.assertEqual(report["instructionObservedBeforeProbe"], False)
        self.assertIsInstance(report["instructionObservedMs"], int)

    @unittest.skipUnless(shutil.which("node") or shutil.which("bun"), "Node or Bun is needed for probe fixtures")
    def test_a_dead_observer_is_reported_and_stops_the_escalation(self):
        # AZQ-1: a reader that stops mid-window cannot look like a quiet stream.
        # The runner's reader records its own stop reason; the probe sees it
        # through the health predicate, so no notice and no replay.
        report = self._run_probe(r"""
import { probeInstructions } from HELPER;
const events = [{initial: true}];
let alive = true;
const report = await probeInstructions({
  events, matches: text => text === NOTICE,
  prompt: async () => { alive = false; },
  settle: async () => {},
  waitFor: async probe => (await probe()) ? 0 : 30,
  now: () => 100,
  healthy: () => alive,
  warmupPrompt: 'warm', probePrompt: 'probe', windows: [10, 30],
});
console.log(JSON.stringify(report()));
""")
        self.assertEqual(report["instructionNotices"], [])
        self.assertEqual(report["instructionObserverHealthy"], False)
        self.assertIsNone(report["instructionObservedMs"])
        self.assertLessEqual(report["instructionAttempts"], 1)

    @unittest.skipUnless(shutil.which("node") or shutil.which("bun"), "Node or Bun is needed for probe fixtures")
    def test_a_live_quiet_stream_is_the_positive_comparison(self):
        report = self._run_probe(r"""
import { probeInstructions } from HELPER;
const events = [{initial: true}];
const report = await probeInstructions({
  events, matches: text => text === NOTICE,
  prompt: async () => {},
  settle: async () => {},
  waitFor: async probe => (await probe()) ? 0 : 30,
  now: () => 100,
  healthy: () => true,
  warmupPrompt: 'warm', probePrompt: 'probe', windows: [10, 30],
});
console.log(JSON.stringify(report()));
""")
        self.assertEqual(report["instructionNotices"], [])
        self.assertEqual(report["instructionObserverHealthy"], True)
        self.assertEqual(report["instructionAttempts"], 2)


class VerdictTests(unittest.TestCase):
    """Policy failures and incomplete observations keep their strict verdicts."""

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
