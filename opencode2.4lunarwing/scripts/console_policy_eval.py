#!/usr/bin/env python3
"""WI#665: evaluate the managed Console policy on a built worker image.

Runs the lane's real opencode binary inside the image against a fake OpenCode
Console on loopback. A credential whose `metadata.server` names the fake makes
the plugin talk to it, so nothing leaves the container (`--network=none`).
Eleven runs:

  1. control: an empty directory in place of `/etc/opencode`;
  2. the image's own managed policy;
  3. the image's policy plus a project `opencode.json` that allows the
     integration and tries to enable automations;
  4. control with a credential that names an organization, so the policy
     resource is `opencode#<org>` (the form a saved Console login takes);
  5. the image's policy with that credential;
  6. control with the Console's own policy statements (`provider.use` deny
     for the lane's own provider and `tool.use` deny for a shell command);
  7. the image's policy with those same Console statements.
  8–9. control/guarded with a Console `integration.use` deny for `*`;
  10–11. control/guarded with that deny for the lane's provider.

The questions are answered by observation, not by reading:

  * does the policy make the plugin stop talking to the Console at all?
  * does a Console-authored skill, provider or MCP server still reach the
    session with it in place, for either form of the credential?
  * what is left of the Console's config document in `/api/config`?
  * does a policy statement in the Console's config still apply? Upstream
    keeps a denied integration's `policies` on purpose
    (`packages/core/src/config.ts:347-360` at the v2.4.4 pin), and those
    statements rank immediately below the managed ones. WI#745 ships managed
    allows for every action upstream enforces, so the recorded answer is no:
    the content is withheld and the Console's `provider.use` and `tool.use`
    denies do not remove the lane's provider or block its tool call. Run 7
    fails if a Console statement starts applying again.
  * can the project document enable automations? Run 3 requires the managed
    false to outrank its explicit true (WI#947).

Instructions and skills share one gate upstream
(`syncInstructionsAndSkills(allowed)`), and both are observed here: the skill
through `/api/skill`, and the Console instruction through the session's
composed instructions (WI#996). A Console instruction becomes an
`InstructionDiscovery.File` (`packages/core/src/plugin/provider/opencode.ts:
513` at the v2.4.4 pin) and the session commits the rendered text as a
`session.instructions.updated` event (`packages/schema/src/session-event.ts:
266-282`), delivered on the public stream at `GET /api/event`.

The library is per-Location plugin state at this pin, not config: the plugin
adds the instruction files at `:513` and the skills at `:514-517`, and the
config document's allow-list (`packages/core/src/config/integration.ts:32-38`)
carries only providers, mcp, policies and websearch. The Location the harness
reads boots before the credential exists; by source the global
`Credential.Event.Switched` should refresh it
(`packages/core/src/credential.ts:237-242`,
`packages/core/src/plugin/provider/opencode.ts:585`), but the session Location
stays silent and the upstream cause is not identified. The runner therefore
reloads the Locations (`POST /api/location/reload`) as a harness workaround,
re-checked at every bump.

    python3 scripts/console_policy_eval.py --image localhost/lunarwing-worker-opencode2:candidate

Exit status is 0 when every run completed, every control run observed both
the Console skill and the Console instruction, every run observed the
instruction baseline, and every guarded run observed neither; 1 when a run
failed, the deny did not hold or the recorded behaviour changed; 2 when a
control run proved nothing (so a guarded run would prove nothing either), a
run never observed the baseline, or run 7's Console document never arrived.

WI#1164: the exit status keeps those meanings, and the control's instruction
observation is reported separately as a verdict class, so a harness
limitation stops reading as an acceptance gap:

  * ``PASS`` — exit 0 and every control observed the Console instruction, with
    every observation the full set names actually observed; the managed
    policy is accepted on the full five-control set.
  * ``OBSERVED`` — every control observed it, but another required condition
    failed or is unproven. This is not policy acceptance.
  * ``HARNESS-INCONCLUSIVE`` (exit 2) — no control observed the instruction,
    or the instruction event stream stopped during observation. The lane's
    acceptance is NOT settled: the driver cannot tell withheld content from a
    broken observation, and the release notes keep the caveat. This is the
    v2.4.4 record, restated as a harness verdict rather than as a missing
    acceptance.

A control that observed the instruction while a guarded run also shows it is
still a FAIL (exit 1); the split only reclassifies the control's own silence.
"""

from __future__ import annotations

import argparse
import json
import pathlib
import shutil
import subprocess
import sys
import tempfile

LANE_ROOT = pathlib.Path(__file__).resolve().parent.parent
RUNNER = LANE_ROOT / "scripts" / "console_policy_eval_runner.ts"
INSTRUCTION_PROBE = RUNNER.with_name("console_instruction_probe.mjs")
LANE_CONFIG = LANE_ROOT / "config" / "opencode2.json"

# The credential, skill and instruction names the runner uses, repeated here
# so the driver can judge the result without trusting the runner's own verdict.
SKILL_MARKER = "wi665-console-eval"
# WI#996: the Console instruction's discovery path and content. The runner
# reports the session's instruction notices verbatim; both markers must appear
# in one notice for the control to have observed the instruction.
INSTRUCTION_MARKER = "OpenCode Console instruction wi665-eval-instruction"
INSTRUCTION_CONTENT = "Console-authored instruction from the WI#665 evaluation harness."
# The organization the saved credential names in runs 4 and 5.
ORGANIZATION = "org_01"
# The tool action:resource run 6's Console policy denies. Its control run
# (the same deny with an empty managed directory) must observe "deny", or the
# managed-allow result proves nothing.
CONSOLE_TOOL_DENY = "shell:wi745-console-policy *"


def _lane_provider() -> str:
    """The lane's own provider ID, the one run 6's Console policy denies."""
    providers = json.loads(LANE_CONFIG.read_text(encoding="utf-8")).get("providers")
    if not isinstance(providers, dict) or not providers:
        raise SystemExit(f"{LANE_CONFIG} defines no provider for the Console policy run")
    return sorted(providers)[0]


def _prepare(root: pathlib.Path) -> pathlib.Path:
    work = root / "workdir"
    work.mkdir(parents=True)
    shutil.copy(LANE_CONFIG, work / "opencode2.json")
    (root / "config-dir").mkdir()
    (root / "empty-etc").mkdir()
    shutil.copy(RUNNER, root / RUNNER.name)
    shutil.copy(INSTRUCTION_PROBE, root / INSTRUCTION_PROBE.name)
    # The image runs as the task uid (10003); the mounted tree is read-only
    # but must be readable, and the working tree must be writable for the
    # server's own state.
    for path in (root, root / "config-dir", root / "empty-etc"):
        path.chmod(0o755)
    work.chmod(0o777)
    for path in (root.rglob("*")):
        if path.is_file():
            path.chmod(0o644)
    return root


def _set_project_allow(root: pathlib.Path, present: bool) -> None:
    """A project document hostile to both managed controls.

    Managed policies evaluate first and managed settings load last, so this
    must lift neither the Console deny nor automations=false (WI#947).
    """
    path = root / "workdir" / "opencode.json"
    if present:
        path.write_text(
            json.dumps(
                {
                    "automations": True,
                    "policies": [
                        {"action": "integration.use", "resource": "opencode*", "effect": "allow"},
                    ]
                }
            ),
            encoding="utf-8",
        )
        path.chmod(0o644)
    elif path.exists():
        path.unlink()


def _run_container(
    image: str,
    root: pathlib.Path,
    *,
    control: bool,
    switches: dict[str, str] | None = None,
) -> dict:
    command = [
        "podman", "run", "--rm",
        "--network=none",
        "--volume", f"{root}:/eval:ro,z",
        "--workdir", "/eval/workdir",
        "--entrypoint", "bun",
    ]
    for name, value in (switches or {}).items():
        command += ["--env", f"{name}={value}"]
    if control:
        # Mask the managed policy so the same image shows the unguarded path.
        command += ["--volume", f"{root / 'empty-etc'}:/etc/opencode:ro,z"]
    command += [image, f"/eval/{RUNNER.name}"]
    print(f"$ {' '.join(command)}", file=sys.stderr)
    result = subprocess.run(command, capture_output=True, text=True, timeout=600)
    payloads = [
        line[len("EVAL_JSON:"):]
        for line in result.stdout.splitlines()
        if line.startswith("EVAL_JSON:")
    ]
    if not payloads:
        raise SystemExit(
            f"run produced no result (exit {result.returncode}):\n"
            f"{result.stdout[-4000:]}\n{result.stderr[-4000:]}"
        )
    payload = json.loads(payloads[-1])
    payload["exit_code"] = result.returncode
    payload["control"] = control
    return payload


def _console_skills(run: dict) -> list[str]:
    return [skill for skill in run.get("consoleSkills", []) if SKILL_MARKER in skill]


def _console_instructions(run: dict) -> list[str]:
    """Composed-instruction notices that carry the Console instruction (WI#996).

    The runner reports every `session.instructions.updated` notice in the
    session context; only one rendered from the Console instruction's
    discovery file carries both the path marker and the instruction content.
    """
    notices = run.get("instructionNotices", [])
    if not isinstance(notices, list):
        return []
    return [
        text
        for text in notices
        if isinstance(text, str) and INSTRUCTION_MARKER in text and INSTRUCTION_CONTENT in text
    ]


def _console_content(run: dict) -> list[str]:
    """Everything Console-authored that reached the session in this run."""
    return [
        *_console_skills(run),
        *_console_instructions(run),
        *run.get("consoleProviders", []),
        *run.get("consoleMcpServers", []),
    ]


def _console_arrived(run: dict) -> bool:
    """Both Console surfaces the deny withholds reached this run (WI#996).

    A control that lacks either proves nothing for the guarded run, so it is
    INCONCLUSIVE rather than a vacuous pass (ARM-2).
    """
    return bool(_console_skills(run)) and bool(_console_instructions(run))


def _observer_healthy(run: dict) -> bool:
    """The instruction event stream survived the whole observation (WI#1164).

    A reader that stopped early cannot distinguish withheld content from an
    observation that ended, so such a run proves nothing about the instruction
    half. Absent the field the run is assumed healthy: this driver only gains
    the field from the WI#1164 runner on.
    """
    stopped = run.get("observerStopped")
    if isinstance(stopped, list) and stopped:
        return False
    return run.get("instructionObserverHealthy") is not False


def _observer_stopped(runs: dict[str, dict]) -> list[str]:
    """Names of the runs whose instruction observer did not survive."""
    return sorted(name for name, run in runs.items() if not _observer_healthy(run))


def _document_states_deny(document: dict, action: str, resource: str) -> bool:
    policies = document.get("policies")
    if not isinstance(policies, list):
        return False
    return any(
        isinstance(policy, dict)
        and policy.get("action") == action
        and policy.get("resource") == resource
        and policy.get("effect") == "deny"
        for policy in policies
    )


def _console_policy_document(run: dict, provider: str) -> bool:
    """The Console document reached run 7 with both deny statements (ARM-3).

    Upstream keeps a withheld integration's policies
    (`packages/core/src/config/integration.ts:32-37` at the v2.4.4 pin), so the
    policies-only copy proves the document reached this Location. Without it,
    `allow` plus a listed provider is what an ineffective reload produces, not
    neutralization.
    """
    documents = [document for document in run.get("integrationDocuments", []) if isinstance(document, dict)]
    return any(
        _document_states_deny(document, "provider.use", provider)
        and _document_states_deny(document, "tool.use", CONSOLE_TOOL_DENY)
        for document in documents
    )


def _document_verdict(control: dict, guarded: dict) -> tuple[int, str]:
    """What /api/config lists for the Console integration, with and without the deny.

    The runner reports the documents the API lists without a path. Upstream
    replaces a denied integration's document with a copy that holds only its
    policies, so the guarded run should still list one, with no other key.
    """
    control_documents = [d for d in control.get("integrationDocuments", []) if isinstance(d, dict)]
    guarded_documents = [d for d in guarded.get("integrationDocuments", []) if isinstance(d, dict)]
    if not any("providers" in document and "mcp" in document for document in control_documents):
        return 2, (
            "RESULT: INCONCLUSIVE for the integration document — /api/config in the control "
            "run lists no path-less document with the Console's providers and MCP servers, "
            "so the probe does not see the document"
        )
    extra = sorted({key for document in guarded_documents for key in document} - {"policies"})
    if extra:
        return 1, (
            "RESULT: INTEGRATION DOCUMENT NOT REDUCED — with the image policy /api/config "
            f"still lists it with {extra}"
        )
    if not guarded_documents:
        return 1, (
            "RESULT: CHANGED — THE INTEGRATION DOCUMENT IS NO LONGER LISTED: with the image "
            "policy /api/config lists no path-less document. The record "
            "(docs/ops/WORKER-CONTAINERS.md, WI#665) says a policies-only copy stays; "
            "re-read upstream and update the record"
        )
    return 0, (
        "RESULT: INTEGRATION DOCUMENT REDUCED TO ITS POLICIES — the control's document "
        "carried the Console's providers and MCP servers; with the image policy "
        f"/api/config lists {json.dumps(guarded_documents)}"
    )


def _organization_verdict(control: dict, guarded: dict) -> tuple[int, str]:
    """Runs 4 and 5: the credential form a saved Console login takes."""
    resource = f"opencode#{ORGANIZATION}"
    if any(run.get("credentialOrganization") != ORGANIZATION for run in (control, guarded)):
        return 2, (
            "RESULT: INCONCLUSIVE for an organization credential — the runner did not "
            f"report a credential for {ORGANIZATION}"
        )
    arrived = (
        _console_arrived(control)
        and control.get("consoleProviders")
        and control.get("consoleMcpServers")
    )
    if not arrived:
        return 2, (
            "RESULT: INCONCLUSIVE for an organization credential — its control run did "
            "not get the Console skill, instruction, provider and MCP server"
        )
    if _console_content(guarded):
        return 1, (
            f"RESULT: DENY DOES NOT HOLD FOR AN ORGANIZATION CREDENTIAL ({resource}) — "
            f"reached the session: {_console_content(guarded)}"
        )
    return 0, (
        f"RESULT: DENY HOLDS FOR AN ORGANIZATION CREDENTIAL ({resource}) — its control "
        "got the Console skill, instruction, provider and MCP server and the guarded "
        "run got none"
    )


def _console_policy_verdict(
    control: dict, guarded: dict, console_policy: dict, provider: str,
) -> tuple[int, str]:
    """Runs 6/7: managed allows neutralize the Console's own statements (WI#745)."""
    if control.get("consoleToolEffect") != "deny":
        return 2, (
            "RESULT: INCONCLUSIVE for a Console tool policy — without the managed "
            f"policy the runner reported `consoleToolEffect={control.get('consoleToolEffect')!r}`, "
            "so it did not observe the deny the managed allow is meant to neutralize"
        )
    if provider in control.get("providerIDs", []):
        return 2, (
            "RESULT: INCONCLUSIVE for a Console provider policy — without the managed "
            f"policy the lane's provider {provider!r} is still listed, so the deny the "
            "managed allow is meant to neutralize was not observed"
        )
    if console_policy.get("consolePolicyDeniesProvider") != provider:
        return 2, (
            "RESULT: INCONCLUSIVE for a Console policy — the runner did not report a "
            f"Console policy statement for provider {provider!r}"
        )
    if not _console_arrived(control):
        return 2, (
            "RESULT: INCONCLUSIVE for a Console policy — its control run did not observe "
            "the Console skill and instruction, so the guarded run proves nothing"
        )
    if _console_content(console_policy):
        return 1, (
            "RESULT: DENY DOES NOT HOLD WHEN THE CONSOLE CARRIES A POLICY — reached the "
            f"session: {_console_content(console_policy)}"
        )
    if console_policy.get("policyDocumentObserved") is not True or not _console_policy_document(
        console_policy, provider
    ):
        return 2, (
            "RESULT: INCONCLUSIVE for a Console policy — the Console document with its "
            f"`provider.use` deny for {provider!r} and `tool.use` deny for "
            f"{CONSOLE_TOOL_DENY!r} did not reach the session Location, so the managed "
            "allow was never exercised (ARM-3)"
        )
    if provider not in guarded.get("providerIDs", []):
        return 2, (
            f"RESULT: INCONCLUSIVE for a Console policy — the lane's provider {provider!r} "
            "is not listed without one either, so its absence would prove nothing"
        )
    tool_effect = console_policy.get("consoleToolEffect")
    if tool_effect == "deny":
        return 1, (
            "RESULT: THE CONSOLE TOOL POLICY STILL APPLIES — the runner reported "
            "`consoleToolEffect='deny'`; the managed allow does not neutralize a "
            "Console `tool.use` deny (WI#745)"
        )
    if tool_effect != "allow":
        return 2, (
            "RESULT: INCONCLUSIVE for a Console tool policy — the runner reported "
            f"`consoleToolEffect={tool_effect!r}`, so it did not observe the decision"
        )
    ask_effect = console_policy.get("consoleToolAskEffect")
    if ask_effect != "ask":
        return 1, (
            "RESULT: A MANAGED ALLOW CHANGED AN UNSAVED ASK — "
            f"the runner reported `consoleToolAskEffect={ask_effect!r}`; a managed "
            "allow must preserve the lower layer's ask and never grant it"
        )
    if console_policy.get("consoleToolDenyEffect") != "deny":
        return 1, "RESULT: A MANAGED ALLOW LIFTED AN ORDINARY PERMISSION DENY"
    if provider not in console_policy.get("providerIDs", []):
        return 1, (
            "RESULT: THE CONSOLE PROVIDER POLICY STILL APPLIES — the Console's "
            f"`provider.use` deny removed the lane's provider {provider!r}; the managed "
            "allow does not neutralize it (WI#745)"
        )
    return 0, (
        "RESULT: CONSOLE POLICIES NEUTRALIZED BY THE MANAGED LAYER — the Console's "
        f"`provider.use` deny left the lane's provider {provider!r} listed, the "
        "`tool.use` deny did not block its assertion, and an ordinary `ask` survives; "
        f"/api/config lists the integration document as "
        f"{json.dumps(console_policy.get('integrationDocuments'))}"
    )


def _integration_policy_verdict(control: dict, guarded: dict, baseline: dict,
                                provider: str, resource: str) -> tuple[int, str]:
    """Observe both the provider and web-search catalog, not just policy text."""
    if any(run.get("consolePolicyDeniesIntegration") != resource for run in (control, guarded)):
        return 2, f"RESULT: INCONCLUSIVE — integration.use {resource!r} was not exercised"
    if not _console_arrived(control):
        return 2, (
            f"RESULT: INCONCLUSIVE — integration.use {resource!r}'s control run did not "
            "observe the Console skill and instruction, so the guarded run proves nothing"
        )
    if provider in control.get("providerIDs", []):
        return 2, "RESULT: INCONCLUSIVE — integration.use control did not remove the lane provider"
    baseline_search = baseline.get("websearchIDs", [])
    if not baseline_search:
        return 2, "RESULT: INCONCLUSIVE — baseline has no web-search provider"
    if resource == "*" and control.get("websearchIDs"):
        return 2, "RESULT: INCONCLUSIVE — wildcard integration.use control did not remove web search"
    if (provider not in guarded.get("providerIDs", [])
            or guarded.get("websearchIDs") != baseline_search or _console_content(guarded)):
        return 1, f"RESULT: integration.use {resource!r} changed provider/web search or lifted Console deny"
    return 0, f"RESULT: integration.use {resource!r} NEUTRALIZED — lane provider and web search unchanged"


def _automations_verdict(project_run: dict) -> tuple[int, str]:
    """Run 3: the task-writable project tries true; managed settings say false."""
    documents = [item for item in project_run.get("automationDocuments", []) if isinstance(item, dict)]
    project = any(
        item.get("path") == "/eval/workdir/opencode.json" and item.get("automations") is True
        for item in documents
    )
    if not project:
        return 2, (
            "RESULT: INCONCLUSIVE for automations — the project document's automations=true "
            "was not observed, so the effective value cannot prove precedence"
        )
    managed = any(
        item.get("path") == "/etc/opencode/opencode.json" and item.get("automations") is False
        for item in documents
    )
    if not managed:
        return 1, "RESULT: AUTOMATIONS CONTROL MISSING — /etc/opencode/opencode.json did not supply false"
    if project_run.get("effectiveAutomations") is not False:
        return 1, (
            "RESULT: PROJECT CONFIG RE-ENABLED AUTOMATIONS — effective value was "
            f"{project_run.get('effectiveAutomations')!r} despite the managed false (WI#947)"
        )
    return 0, "RESULT: AUTOMATIONS DISABLED — managed false outranks the project document's true"


def _instruction_observed_label(run: dict) -> str:
    """The observed instruction latency, or the fact that none was observed.

    WI#1164: `instruction:<n>ms` alone read as "waited n ms" even when the
    window had closed without a notice. A run that observed nothing says so.
    """
    if run.get("instructionObservedBeforeProbe") is True:
        return "before-probe"
    observed = run.get("instructionObservedMs")
    if isinstance(observed, int) and not isinstance(observed, bool):
        return f"{observed}ms"
    return "none"


def _instruction_verdict_class(runs: dict[str, dict]) -> str:
    """How to read the Console instruction observation (WI#1164).

    The instruction half is the one control that never observed at the
    v2.4.4 pin. Splitting the verdict keeps the exit status unchanged while
    naming what the silence means: the guarded lane is observed to withhold
    the skill, provider and MCP server, but the instruction half is still
    unproven, so the release notes keep their caveat.
    """
    controls = [name for name in runs if name.endswith("control")]
    if not controls:
        return "UNKNOWN"
    observed = [name for name in controls if _console_instructions(runs[name])]
    if len(observed) == len(controls):
        return "PASS"
    if not observed:
        return "HARNESS-INCONCLUSIVE"
    return f"PARTIAL ({len(observed)}/{len(controls)} controls)"


def _full_set_missing(runs: dict[str, dict]) -> list[str]:
    """Observations the full-set acceptance names that this run set lacks.

    WI#1164 (AZQ-2): the claim is about five observations, not five run names.
    Both catalog halves must be positively observed in the control, and the
    automation contrast must hold in the guarded run as well as against the
    project document's `true`.
    """
    control = runs.get("control", {})
    guarded = runs.get("guarded", {})
    project_allow = runs.get("project_allow", {})
    missing = []
    if not control.get("consoleProviders"):
        missing.append("the control observed no Console provider")
    if not control.get("consoleMcpServers"):
        missing.append("the control observed no Console MCP server")
    if guarded.get("effectiveAutomations") is not False:
        missing.append("the guarded run did not read automations=false")
    if _automations_verdict(project_allow)[0] != 0:
        missing.append("the project document's automations=true contrast is unproven")
    return missing


def _instruction_class_line(runs: dict[str, dict], status: int) -> str:
    """The named verdict for the instruction control (WI#1164).

    The full-set claim also needs the observations it names: a catalog half the
    control never received, or an automation contrast the guarded run does not
    show, is missing evidence rather than a silent pass.
    """
    verdict_class = _instruction_verdict_class(runs)
    if _observer_stopped(runs):
        return (
            "INSTRUCTION CONTROL: HARNESS-INCONCLUSIVE — the instruction event "
            "stream stopped during observation, so no instruction observation "
            f"stands (exit {status})"
        )
    missing = _full_set_missing(runs)
    if verdict_class == "PASS" and status == 0 and not missing:
        detail = (
            "every control observed the Console instruction, so the managed policy "
            "is accepted on the full five-control set"
        )
    elif verdict_class == "PASS" and status == 0:
        verdict_class = "OBSERVED"
        detail = (
            f"every control observed the Console instruction, but {'; '.join(missing)}, "
            "so the full five-control set is not established"
        )
    elif verdict_class == "PASS":
        verdict_class = "OBSERVED"
        detail = f"every control observed the Console instruction; policy acceptance failed or is unproven (exit {status})"
    else:
        detail = (
            "the instruction control is not settled at this pin; this observation "
            f"does not establish policy acceptance (exit {status}). Runtime evidence "
            "or an explicit maintainer decision is still required."
        )
    return f"INSTRUCTION CONTROL: {verdict_class} — {detail}"


def _verdict(runs: dict[str, dict], provider: str) -> tuple[int, list[str]]:
    status, lines = _policy_verdict(runs, provider)
    # Failures outrank a missing control or baseline, including early returns.
    leaking = [name for name, run in runs.items()
               if not name.endswith("control") and _console_content(run)]
    if leaking:
        status = 1
        lines.append(f"RESULT: DENY DOES NOT HOLD — Console content reached guarded runs: {leaking}")
    stopped = _observer_stopped(runs)
    if stopped and status != 1:
        # An observer that died mid-window cannot certify that a later silence
        # was the policy's doing, so the run proves nothing (AZQ-1).
        status = 2
        lines.append(
            "RESULT: INCONCLUSIVE — the instruction event stream stopped in: "
            f"{', '.join(stopped)}; a later silence there is not evidence of "
            "withheld content"
        )
    automation = _automations_verdict(runs["project_allow"])
    if status != 1 and automation[0] != 0:
        # The full-set claim names the automation contrast; an unproven or
        # failed one is a policy failure, not a silent pass (AZQ-2).
        status = automation[0]
        lines.append(
            "RESULT: AUTOMATIONS CONTRAST NOT ESTABLISHED — the full-set acceptance "
            "needs the managed false to outrank the project document's true"
        )
    if status != 1 and runs["guarded"].get("effectiveAutomations") is not False:
        # The contrast must be shown, not merely unrefuted by the project run.
        status = 1
        lines.append(
            "RESULT: AUTOMATIONS CONTRAST NOT SHOWN — the guarded run read "
            f"effectiveAutomations={runs['guarded'].get('effectiveAutomations')!r}, so the "
            "managed automations=false was not observed to be in effect"
        )
    lines.append(_instruction_class_line(runs, status))
    return status, lines


def _policy_verdict(runs: dict[str, dict], provider: str) -> tuple[int, list[str]]:
    lines = []
    control, guarded, project_allow = runs["control"], runs["guarded"], runs["project_allow"]
    control_skills = _console_skills(control)
    control_instructions = _console_instructions(control)
    control_requests = control.get("consoleRequests", [])
    guarded_requests = guarded.get("consoleRequests", [])
    labels = {
        "control": "control (no managed policy)",
        "guarded": "guarded (image policy)",
        "project_allow": "guarded + project allow",
        "organization_control": f"control, credential for {ORGANIZATION}",
        "organization_guarded": f"guarded, credential for {ORGANIZATION}",
        "console_policy_control": f"control, Console policy denies provider {provider} and a tool",
        "console_policy": f"guarded, Console policy denies provider {provider} and a tool",
        "integration_all_control": "control, integration.use deny *",
        "integration_all": "guarded, integration.use deny *",
        "integration_provider_control": f"control, integration.use deny {provider}*",
        "integration_provider": f"guarded, integration.use deny {provider}*",
    }

    for name, label in labels.items():
        run = runs[name]
        lines.append(
            f"{label}: ok={run.get('ok')} policy_present={run.get('managedPolicyPresent')} "
            f"requests={len(run.get('consoleRequests', []))} "
            f"console_skills={len(_console_skills(run))} "
            f"console_instructions={len(_console_instructions(run))} "
            f"console_providers={run.get('consoleProviders', [])} "
            f"console_mcp={run.get('consoleMcpServers', [])} "
            f"lane_provider_listed={provider in run.get('providerIDs', [])}"
            f" websearch={run.get('websearchIDs', [])}"
            f" tool={run.get('consoleToolEffect')} ask={run.get('consoleToolAskEffect')}"
            f" permission_deny={run.get('consoleToolDenyEffect')}"
            f" automations={run.get('effectiveAutomations')}"
            f" baseline_observed={run.get('baselineObserved')}"
            f" policy_document_observed={run.get('policyDocumentObserved')}"
            f" waits=baseline:{run.get('baselineWaitMs')}ms"
            f" skill:{run.get('consoleSkillWaitMs')}ms"
            f" policy:{run.get('policyDocumentWaitMs')}ms"
            f" instruction_observed:{_instruction_observed_label(run)}"
            f" attempts:{run.get('instructionAttempts')}"
            f" warmup:{run.get('instructionWarmupIssued')}"
            f" observer_healthy:{_observer_healthy(run)}"
        )
        if run.get("error"):
            lines.append(f"  error: {run['error']}")
        for request in run.get("consoleRequests", []):
            lines.append(f"  {request}")

    if not all(run.get("ok") for run in runs.values()):
        lines.append("RESULT: INCONCLUSIVE — a run failed")
        return 1, lines
    missing = []
    if not control_skills:
        missing.append("skill")
    if not control_instructions:
        missing.append(
            "instruction (the session's composed instructions carried no "
            f"{INSTRUCTION_MARKER!r} notice with the instruction content)"
        )
    if missing:
        lines.append(
            "RESULT: INCONCLUSIVE — the control run observed no Console "
            f"{' or '.join(missing)}, so the guarded runs could not distinguish "
            "withheld Console content from a broken harness"
        )
        if not control_instructions and control_skills:
            lines.append(
                "  instruction half: the runner warmed the session, escalated its wait "
                f"and still saw no {INSTRUCTION_MARKER!r} notice in the control, so the "
                "instruction control is unproven at this pin. This alone proves "
                "neither policy acceptance nor a lane defect."
            )
        return 2, lines
    if not control_requests:
        lines.append("RESULT: INCONCLUSIVE — the control run made no Console request")
        return 2, lines
    unobserved_baseline = sorted(
        name for name, run in runs.items() if run.get("baselineObserved") is not True
    )
    if unobserved_baseline:
        lines.append(
            "RESULT: INCONCLUSIVE — the instruction baseline was not observed in: "
            f"{', '.join(unobserved_baseline)}; a silent guarded run there proves nothing (ARM-4)"
        )

    guarded_content = _console_content(guarded)
    if guarded_content:
        lines.append(
            "RESULT: DENY DOES NOT HOLD — Console content reached the guarded session: "
            f"{guarded_content}"
        )
        status = 1
    else:
        lines.append(
            "RESULT: DENY HOLDS for Console content — the control observed the Console skill "
            "and instruction and the guarded run observed neither"
        )
        status = 2 if unobserved_baseline else 0
    allow_content = _console_content(project_allow)
    if allow_content:
        lines.append(
            "RESULT: A PROJECT ALLOW LIFTS THE DENY — managed policies were not decisive: "
            f"{allow_content}"
        )
        status = 1
    else:
        lines.append(
            "RESULT: A PROJECT ALLOW DOES NOT LIFT THE DENY — the managed statement outranks it"
        )
    control_merge = bool(control.get("consoleProviders")) and bool(control.get("consoleMcpServers"))
    guarded_merge = bool(guarded.get("consoleProviders")) or bool(guarded.get("consoleMcpServers"))
    if guarded_merge:
        lines.append(
            "RESULT: CONFIG MERGE NOT WITHHELD — a Console provider or MCP server reached "
            "the guarded session"
        )
        status = 1
    elif not control_merge:
        # Either half missing proves nothing: the guarded run's silence is
        # indistinguishable from a control that never received the merge.
        lines.append(
            "RESULT: INCONCLUSIVE for the config merge — the control run got no Console "
            "provider or MCP server, so the guarded run proves nothing there"
        )
        status = 2
    else:
        lines.append(
            "RESULT: CONFIG MERGE WITHHELD — the control got a Console provider and MCP "
            "server and the guarded run got neither"
        )
    if guarded_requests:
        lines.append(
            "RESULT: DENY DOES NOT STOP THE REQUESTS — the guarded run still contacted the "
            "Console; the policy withholds what it supplies, not the egress"
        )
    else:
        lines.append(
            "RESULT: DENY ALSO STOPS THE REQUESTS — the guarded run made no Console request"
        )
    for extra_status, line in (
        _document_verdict(control, guarded),
        _automations_verdict(project_allow),
        _organization_verdict(runs["organization_control"], runs["organization_guarded"]),
        _console_policy_verdict(runs["console_policy_control"], guarded, runs["console_policy"], provider),
        _integration_policy_verdict(runs["integration_all_control"], runs["integration_all"], guarded, provider, "*"),
        _integration_policy_verdict(runs["integration_provider_control"], runs["integration_provider"], guarded, provider, f"{provider}*"),
    ):
        lines.append(line)
        # A failed deny (1) outranks an inconclusive control (2), which
        # outranks a pass.
        if extra_status == 1 or (extra_status == 2 and status == 0):
            status = extra_status
    return status, lines


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--image",
        default="localhost/lunarwing-worker-opencode2:candidate",
        help="built worker image to evaluate",
    )
    args = parser.parse_args()
    if not RUNNER.is_file():
        print(f"missing evaluation runner {RUNNER}", file=sys.stderr)
        return 1
    provider = _lane_provider()
    organization = {"WI665_EVAL_ORG": ORGANIZATION}
    console_deny = {
        "WI665_EVAL_DENY_PROVIDER": provider,
        "WI665_EVAL_DENY_TOOL": CONSOLE_TOOL_DENY,
    }

    runs = {}
    with tempfile.TemporaryDirectory(prefix="wi665-eval-") as temporary:
        root = _prepare(pathlib.Path(temporary).resolve())
        runs["control"] = _run_container(args.image, root, control=True)
        runs["guarded"] = _run_container(args.image, root, control=False)
        _set_project_allow(root, True)
        runs["project_allow"] = _run_container(args.image, root, control=False)
        _set_project_allow(root, False)
        runs["organization_control"] = _run_container(
            args.image, root, control=True, switches=organization,
        )
        runs["organization_guarded"] = _run_container(
            args.image, root, control=False, switches=organization,
        )
        runs["console_policy_control"] = _run_container(
            args.image, root, control=True, switches=console_deny,
        )
        runs["console_policy"] = _run_container(
            args.image, root, control=False, switches=console_deny,
        )
        for label, resource in (("integration_all", "*"), ("integration_provider", f"{provider}*")):
            switches = {"WI745_EVAL_DENY_INTEGRATION": resource}
            runs[f"{label}_control"] = _run_container(args.image, root, control=True, switches=switches)
            runs[label] = _run_container(args.image, root, control=False, switches=switches)

    status, lines = _verdict(runs, provider)
    print("\n".join(lines))
    return status


if __name__ == "__main__":
    sys.exit(main())
