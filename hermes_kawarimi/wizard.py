"""Guided import flow: ask for every choice, then validate before writing.

The CLI already accepts every decision as a flag. That is right for automation
and unreadable for an operator who has to answer six questions in the right
order — and a wrong answer is only discovered after a tenant has been
provisioned. This module asks for each choice with ``questionary`` (falling
back to ``input`` when it is not installed), shows what the source agent
actually contains so the choices can be made against real counts, and then
runs every check that can be made *before* anything is written.

Validation is the point. A dry-run import writes nothing, so the wizard can
extract and map the agent, render the report, and refuse on the failures that
would otherwise surface only after provisioning:

* the source home must exist and be a directory;
* the tenant name must pass ``ImportPlan.validate`` and must not already exist
  (unless ``--force`` is chosen);
* an API-backed Mem0 store with no ``--mem0-api-base`` is a *decision*, not a
  failure: the wizard shows it and asks whether to continue without it;
* anything the mapped agent warns about is shown in full before the operator
  confirms.

Nothing here writes: the wizard returns a plan, and the caller decides whether
to run the import (dry-run by default) or save it.
"""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from pathlib import Path

from hermes_kawarimi.config import ImportPlan
from hermes_kawarimi.extract import extract, resolve_source
from hermes_kawarimi.mapper import map_agent
from hermes_kawarimi.model import MappedAgent

WORKERS = (
    ("with_pebble", "Pebble worker"),
    ("with_opencode", "opencode worker"),
    ("with_kimi", "Kimi worker"),
)


# --------------------------------------------------------------------------- #
# Prompt helpers (questionary with an input() fallback)
# --------------------------------------------------------------------------- #


def _readline(prompt: str) -> str:
    """``input`` that reports exhausted stdin as "no answer", not a traceback."""
    try:
        return input(prompt)
    except EOFError:
        print("")
        return ""


def _interactive() -> bool:
    """True only when both stdin and stdout are a terminal.

    questionary renders its prompts with prompt_toolkit and needs a TTY: on a
    pipe it echoes the default into the answer and the flow becomes unusable,
    so a non-interactive run (CI, a heredoc, `| tee`) takes the plain-input
    path instead.
    """
    import sys

    try:
        return sys.stdin.isatty() and sys.stdout.isatty()
    except (AttributeError, ValueError):
        return False


def _q_text(label: str, *, default: str = "") -> str:
    try:
        import questionary

        if not _interactive():
            raise RuntimeError("not a terminal")
        result = questionary.text(label, default=default).ask()
        if result is None:
            raise KeyboardInterrupt
        # questionary pre-fills the default, so a bare Enter returns it
        # verbatim; the plain-input path below applies its own fallback.
        return result.strip() or default
    except KeyboardInterrupt:
        raise
    except Exception:
        prompt = f"{label}: " if not default else f"{label} [{default}]: "
        return _readline(prompt).strip() or default


def _q_confirm(label: str, *, default: bool = False) -> bool:
    try:
        import questionary

        if not _interactive():
            raise RuntimeError("not a terminal")
        answer = questionary.confirm(label, default=default).ask()
        if answer is None:
            raise KeyboardInterrupt
        return bool(answer)
    except KeyboardInterrupt:
        raise
    except Exception:
        suffix = " [Y/n]" if default else " [y/N]"
        raw = _readline(f"{label}{suffix}: ").strip().lower()
        return default if not raw else raw in ("y", "yes")


def _q_checkbox(label: str, choices: list[str]) -> list[str]:
    try:
        import questionary

        if not _interactive():
            raise RuntimeError("not a terminal")
        result = questionary.checkbox(label, choices=choices).ask()
        if result is None:
            raise KeyboardInterrupt
        return list(result or [])
    except KeyboardInterrupt:
        raise
    except Exception:
        print(f"{label} (comma-separated numbers, blank for none):")
        for index, choice in enumerate(choices, 1):
            print(f"   {index}) {choice}")
        raw = _readline("> ").strip()
        if not raw:
            return []
        picked = {int(part) - 1 for part in raw.split(",") if part.strip().isdigit()}
        return [choices[i] for i in sorted(picked) if 0 <= i < len(choices)]


# --------------------------------------------------------------------------- #
# Validation
# --------------------------------------------------------------------------- #


@dataclass
class Validation:
    """What the wizard checked, and what it found."""

    errors: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)
    decisions: list[str] = field(default_factory=list)

    @property
    def ok(self) -> bool:
        return not self.errors


def validate_source(source: str) -> list[str]:
    """Errors that make an import of *source* impossible."""
    home = resolve_source(source or None)
    if not home.exists():
        return [f"Hermes home not found: {home}"]
    if not home.is_dir():
        return [f"Hermes home is not a directory: {home}"]
    return []


def validate_plan(plan: ImportPlan, existing_tenants: list[str] | None = None) -> list[str]:
    """Errors in the plan itself, including a tenant name already in use."""
    errors = []
    if not plan.tenant.strip():
        errors.append("tenant name is required")
        return errors
    problem = plan.validate()
    if problem:
        errors.append(problem)
    if plan.with_vision:
        errors.append(
            "--with-vision is not supported by mt-admin; provision vision manually "
            "after the import"
        )
    known = existing_tenants if existing_tenants is not None else _known_tenants()
    if plan.tenant in known and not plan.force:
        errors.append(
            f"tenant '{plan.tenant}' already exists — choose another name or reuse it "
            "with --force"
        )
    return errors


def _known_tenants() -> list[str]:
    """Tenant names the host knows about, or ``[]`` when it cannot be read."""
    try:
        from lunarwing_mt_onboard import secrets_ops

        return secrets_ops.list_tenants()
    except Exception:  # no root, no mt-admin, no registry
        return []


def review(mapped: MappedAgent) -> Validation:
    """Turn a mapped agent's report into errors, warnings and decisions."""
    result = Validation()
    counts = mapped.counts()
    if counts["memory_docs"] == 0 and counts["conversations"] == 0 and counts["jobs"] == 0:
        result.errors.append(
            "the source agent has no documents, conversations or jobs — "
            "this is not a Hermes home"
        )
    result.warnings.extend(mapped.warnings)

    for store_warning in mapped.warnings:
        if "behind an API" in store_warning:
            result.decisions.append(
                f"{store_warning} — pass --mem0-api-base to read it, or continue "
                "without that memory"
            )
    if counts["skills"] > 100:
        result.decisions.append(
            f"{counts['skills']} skills exceeds LunarWing's 100-skill discovery cap; "
            "some would be silently dropped"
        )
    return result


# --------------------------------------------------------------------------- #
# The flow
# --------------------------------------------------------------------------- #


@dataclass
class WizardResult:
    plan: ImportPlan
    source_path: str
    mapped: MappedAgent
    validation: Validation
    confirmed: bool = False


def run_wizard(
    plan: ImportPlan | None = None,
    *,
    out=print,
) -> WizardResult:
    """Ask for every choice, validate, and return a plan to run or save."""
    plan = plan or ImportPlan()
    source = _ask_source(plan, out)
    errors = validate_source(source)
    if errors:
        return _failed(plan, source, errors)

    mapped, source_path = _extract(source, plan)
    _render_counts(source_path, mapped, out)
    _render_review(mapped, out)

    _ask_tenant(plan, out)
    _ask_force(plan, out)
    _ask_workers(plan, out)
    _ask_mem0(plan, out, mapped)
    _ask_copy_dirs(plan, out)
    _ask_start(plan, out)

    validation = review(mapped)
    validation.errors.extend(validate_plan(plan))
    if not validation.ok:
        return WizardResult(plan, source_path, mapped, validation, confirmed=False)

    _render_validation(validation, out)
    confirmed = _q_confirm("Run the import now?", default=False)
    if not confirmed and _q_confirm("Save this plan to a file?", default=True):
        path = _q_text("Plan file", default=f"{plan.tenant or 'hermes'}-import.json")
        if path.strip():
            plan.to_json(path)
            out(f"saved import plan -> {path}")
    return WizardResult(plan, source_path, mapped, validation, confirmed=confirmed)


def _failed(plan: ImportPlan, source: str, errors: list[str]) -> WizardResult:
    validation = Validation(errors=errors)
    return WizardResult(
        plan, source, MappedAgent(warnings=[]), validation, confirmed=False
    )


def _extract(source: str, plan: ImportPlan) -> tuple[MappedAgent, str]:
    snap = extract(
        source,
        include_archived=plan.include_archived,
        mem0_api_base=plan.mem0_api_base,
    )
    return map_agent(snap), snap.source_path


def _ask_source(plan: ImportPlan, out) -> str:
    """Ask for the Hermes home, keeping the default when nothing is typed."""
    default = plan.source or str(resolve_source(None))
    answer = _q_text("Hermes home directory", default=default).strip()
    plan.source = answer or default
    out(f"source: {plan.source}")
    return plan.source


def _ask_tenant(plan: ImportPlan, out) -> None:
    answer = _q_text("Target tenant name (also the owner scope)", default=plan.tenant)
    plan.tenant = answer.strip()
    out(f"tenant: {plan.tenant or '(none)'}")


def _ask_force(plan: ImportPlan, out) -> None:
    if not plan.tenant.strip():
        return
    known = _known_tenants()
    if plan.tenant not in known:
        return
    plan.force = _q_confirm(
        f"tenant '{plan.tenant}' already exists — reuse it?", default=False
    )
    out(f"reuse existing tenant: {plan.force}")


def _ask_workers(plan: ImportPlan, out) -> None:
    labels = [label for _, label in WORKERS]
    chosen = _q_checkbox("Workers to provision with the tenant", labels)
    picked = {label for label in chosen}
    for attribute, label in WORKERS:
        setattr(plan, attribute, label in picked)
    out(f"workers: {', '.join(sorted(picked)) or 'none'}")


def _ask_mem0(plan: ImportPlan, out, mapped: MappedAgent | None = None) -> None:
    """Offer the API read only when the source actually has one behind an API."""
    if mapped is not None and not _has_api_backed_mem0(mapped):
        return
    if not _q_confirm(
        "Read an API-backed Mem0 store (platform / self-hosted)?", default=False
    ):
        return
    base = _q_text(
        "Mem0 API base URL (https://…, or http:// on loopback)",
        default=plan.mem0_api_base,
    ).strip()
    plan.mem0_api_base = base
    out(f"mem0 api base: {base or '(none)'}")


def _has_api_backed_mem0(mapped: MappedAgent) -> bool:
    """True when the source reported a Mem0 store that cannot be read on disk."""
    return any("behind an API" in warning for warning in mapped.warnings)


def _ask_copy_dirs(plan: ImportPlan, out) -> None:
    if not _q_confirm(
        "Copy extra directories besides <home>/workspace?", default=False
    ):
        return
    raw = _q_text("Directories (comma-separated, relative to the Hermes home)")
    dirs = [part.strip() for part in raw.split(",") if part.strip()]
    plan.copy_dirs = json.dumps(dirs) if dirs else ""
    out(f"copy dirs: {', '.join(dirs) or '(none)'}")


def _ask_start(plan: ImportPlan, out) -> None:
    plan.start = _q_confirm(
        "Start the tenant after the import? (no = leave it staged/stopped)",
        default=plan.start,
    )
    out(f"start after import: {plan.start}")


# --------------------------------------------------------------------------- #
# Rendering
# --------------------------------------------------------------------------- #


def _render_counts(source_path: str, mapped: MappedAgent, out) -> None:
    counts = mapped.counts()
    out("")
    out(f"Hermes agent: {source_path}")
    out("  memory documents : " + str(counts["memory_docs"]))
    out("  conversations    : " + str(counts["conversations"]))
    out("  messages         : " + str(counts["messages"]))
    out("  agent jobs       : " + str(counts["jobs"]))
    out("  job events       : " + str(counts["job_events"]))
    out("  secrets          : " + str(counts["secrets"]))
    out("  settings         : " + str(counts["settings"]))
    out("  skills           : " + str(counts["skills"]))
    out("  provider facts   : " + str(counts["provider_facts"]))


def _render_review(mapped: MappedAgent, out) -> None:
    if not mapped.warnings:
        return
    out("")
    out(f"Source warnings ({len(mapped.warnings)}):")
    for warning in mapped.warnings[:15]:
        out(f"  ! {warning}")
    if len(mapped.warnings) > 15:
        out(f"  … and {len(mapped.warnings) - 15} more")


def _render_validation(validation: Validation, out) -> None:
    out("")
    if validation.decisions:
        out("Decisions:")
        for decision in validation.decisions:
            out(f"  ? {decision}")
    if validation.warnings:
        out(f"Warnings ({len(validation.warnings)}):")
        for warning in validation.warnings[:15]:
            out(f"  ! {warning}")
    if validation.errors:
        out("Errors:")
        for error in validation.errors:
            out(f"  x {error}")


def plan_from_file(path: str | Path) -> ImportPlan:
    """Load a saved plan, so a wizard run can be resumed non-interactively."""
    return ImportPlan.from_json(path)
