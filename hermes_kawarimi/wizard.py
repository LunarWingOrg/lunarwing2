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
import re
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import urlsplit

from hermes_kawarimi import leftovers, mem0_api, workspace_files
from hermes_kawarimi.config import ImportPlan
from hermes_kawarimi.extract import extract, resolve_source
from hermes_kawarimi.mapper import map_agent
from hermes_kawarimi.model import MappedAgent

# The shared leftovers renderer emits rich markup; this printer takes plain
# text, so strip it the way cli.out's no-rich fallback does.
_PLAIN_MARKUP = re.compile(r"\[/?[a-zA-Z0-9 _#=]+\]")

WORKERS = (
    ("with_pebble", "Pebble worker"),
    ("with_opencode", "opencode worker"),
    ("with_kimi", "Kimi worker"),
)

# Database backends mt-admin can provision, in the order the wizard offers them.
DATABASE_BACKENDS = ("postgres", "libsql-local")


# --------------------------------------------------------------------------- #
# Prompt helpers (questionary with an input() fallback)
# --------------------------------------------------------------------------- #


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
    except (ImportError, RuntimeError, OSError):
        prompt = f"{label}: " if not default else f"{label} [{default}]: "
        return input(prompt).strip() or default


def _q_confirm(label: str, *, default: bool = False) -> bool:
    try:
        import questionary

        if not _interactive():
            raise RuntimeError("not a terminal")
        answer = questionary.confirm(label, default=default).ask()
        if answer is None:
            raise KeyboardInterrupt
        return bool(answer)
    except (ImportError, RuntimeError, OSError):
        suffix = " [Y/n]" if default else " [y/N]"
        raw = input(f"{label}{suffix}: ").strip().lower()
        return default if not raw else raw in ("y", "yes")


def _q_select(label: str, choices: list[str], default: str) -> str:
    """One of *choices*, defaulting to *default* on a bare Enter."""
    try:
        import questionary

        if not _interactive():
            raise RuntimeError("not a terminal")
        result = questionary.select(label, choices=choices, default=default).ask()
        if result is None:
            raise KeyboardInterrupt
        return str(result)
    except (ImportError, RuntimeError, OSError):
        print(f"{label}:")
        for index, choice in enumerate(choices, 1):
            print(f"   {index}) {choice}{' *' if choice == default else ''}")
        raw = input("> ").strip()
        if not raw:
            return default
        if raw.isdigit() and 1 <= int(raw) <= len(choices):
            return choices[int(raw) - 1]
        return raw if raw in choices else default


def _q_checkbox(label: str, choices: list[str], defaults: tuple[str, ...] = ()) -> list[str]:
    try:
        import questionary

        if not _interactive():
            raise RuntimeError("not a terminal")
        options = [questionary.Choice(c, checked=c in defaults) for c in choices]
        result = questionary.checkbox(label, choices=options).ask()
        if result is None:
            raise KeyboardInterrupt
        return list(result or [])
    except (ImportError, RuntimeError, OSError):
        print(f"{label} (comma-separated numbers, blank to keep, 0 for none):")
        for index, choice in enumerate(choices, 1):
            print(f"   {index}) {choice}{' *' if choice in defaults else ''}")
        raw = input("> ").strip()
        if not raw:
            return list(defaults)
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
    if plan.tensorzero_url:
        url = urlsplit(plan.tensorzero_url)
        if url.username is not None or url.query or url.fragment:
            errors.append("TensorZero URL must not include credentials, query or fragment")
    if plan.database_backend.strip() not in ("", *DATABASE_BACKENDS):
        errors.append(
            f"unsupported database backend {plan.database_backend!r}; choose one of: "
            f"{', '.join(DATABASE_BACKENDS)}"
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
    except (ImportError, OSError, ValueError):  # no root, no mt-admin, no registry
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
    result.decisions.extend(_leftover_decisions(mapped))
    return result


def _leftover_decisions(mapped: MappedAgent) -> list[str]:
    """What the import leaves behind is a decision, never a silent omission.

    A home whose schedules were dropped used to produce the same wizard
    counts and the same validation as a home that never had any (WI#1324).
    """
    inventory = mapped.leftovers
    if inventory is None:
        return []
    decisions = []
    for item in inventory.present:
        decisions.append(f"{item.count_line} — {item.reason}")
    if inventory.unreadable:
        decisions.append(
            f"{inventory.unreadable} leftover entr(y/ies) could not be read and are "
            "not counted; check the source home's permissions before relying on "
            "these counts"
        )
    return decisions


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
    save_path: str | None = None


def run_wizard(
    plan: ImportPlan | None = None,
    *,
    save_path: str | None = None,
    out=print,
) -> WizardResult:
    """Ask for every choice, validate, and return a plan to run or save."""
    plan = plan or ImportPlan()
    source = _ask_source(plan, out)
    errors = validate_source(source)
    if errors:
        return _failed(plan, source, errors)

    _ask_tenant(plan, out)
    _ask_force(plan, out)
    if plan.tenant not in _known_tenants():
        _ask_database_backend(plan, out)
    _ask_workers(plan, out)
    _ask_copy_dirs(plan, out)
    _ask_start(plan, out)
    errors = validate_plan(plan)
    if errors:
        return _failed(plan, source, errors)
    try:
        roots = workspace_files.source_roots(resolve_source(source), plan.copy_dir_list())
        copy = workspace_files.plan_copy(roots)
    except workspace_files.WorkspaceCopyError as exc:
        return _failed(plan, source, [str(exc)])

    # Resolve provider consent before the one full extraction. A saved
    # endpoint can prefill the prompt but never authorizes a request.
    _ask_mem0(plan, out)
    mapped, source = _extract(source, plan)

    validation = review(mapped)
    _render_validation(validation, out)
    if not validation.ok:
        return WizardResult(plan, source, mapped, validation)

    _render_counts(source, mapped, out)
    _render_leftovers(mapped, out)
    for report in copy.reports:
        out(f"  workspace: {report.source} ({report.files_planned} files, {len(report.skipped)} skipped)")
    out("Plan (PostgreSQL):")
    for name, value in plan.to_dict().items():
        out(f"  {name}: {json.dumps(plan.copy_dir_list() if name == 'copy_dirs' else value)}")

    if not plan.apply and not save_path and _q_confirm("Save this dry-run plan to a file?"):
        save_path = _q_text("Plan file", default=f"{plan.tenant}-import.json")
    actions = []
    if save_path:
        actions.append(f"save the plan to {save_path}")
    if plan.apply:
        actions.append(f"apply this import to tenant '{plan.tenant}'")
    confirmed = not actions or _q_confirm(f"Confirm: {' and '.join(actions)}?", default=False)
    return WizardResult(plan, source, mapped, validation, confirmed, save_path)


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
        f"tenant '{plan.tenant}' already exists — reuse it?", default=plan.force
    )
    out(f"reuse existing tenant: {plan.force}")


def _ask_database_backend(plan: ImportPlan, out) -> None:
    """Pick the backend mt-admin provisions for the tenant.

    Reusing an existing tenant (``--force``) never changes its backend: the
    registry refuses a switch, so the question is only asked for a new tenant.
    """
    current = plan.database_backend.strip() or "postgres"
    if current not in DATABASE_BACKENDS:
        current = "postgres"
    answer = _q_select(
        "Database backend for the tenant (libsql-local = embedded file the "
        "daemon owns; no remote replica)",
        list(DATABASE_BACKENDS),
        current,
    )
    plan.database_backend = answer
    out(f"database backend: {plan.database_backend}")


def _ask_workers(plan: ImportPlan, out) -> None:
    labels = [label for _, label in WORKERS]
    defaults = tuple(label for attr, label in WORKERS if getattr(plan, attr))
    chosen = _q_checkbox("Workers to provision with the tenant", labels, defaults)
    picked = {label for label in chosen}
    for attribute, label in WORKERS:
        setattr(plan, attribute, label in picked)
    out(f"workers: {', '.join(sorted(picked)) or 'none'}")


def _ask_mem0(plan: ImportPlan, out) -> None:
    """Offer a read for an API-backed source or an operator-selected URL."""
    if not plan.mem0_api_base and not mem0_api.api_configured(resolve_source(plan.source)):
        return
    if plan.mem0_api_base:
        problem = mem0_api.validate_base(plan.mem0_api_base)
        if problem:
            raise ValueError(problem)
        out(f"Selected Mem0 endpoint: {plan.mem0_api_base}")
    if not _q_confirm(
        "Read an API-backed Mem0 store (platform / self-hosted)?", default=False
    ):
        plan.mem0_api_base = ""
        return
    base = _q_text(
        "Mem0 API base URL (https://…, or http:// on loopback)",
        default=plan.mem0_api_base,
    ).strip()
    if not base:
        raise ValueError("Mem0 API base URL required for a provider read")
    problem = mem0_api.validate_base(base)
    if problem:
        raise ValueError(problem)
    plan.mem0_api_base = base
    out(f"mem0 api base: {base or '(none)'}")


def _ask_copy_dirs(plan: ImportPlan, out) -> None:
    if plan.copy_dir_list():
        out(f"Extra directories: {', '.join(plan.copy_dir_list())}")
        if not _q_confirm("Change the selected extra directories?", default=False):
            return
        plan.copy_dirs = ""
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


def _render_leftovers(mapped: MappedAgent, out) -> None:
    """The same "What stays behind" summary the CLI prints (WI#1324).

    The wizard's ``out`` is a plain printer, so the renderer's markup is
    stripped here exactly as ``cli.out``'s fallback strips it.
    """
    for line in leftovers.leftover_lines(mapped.leftovers):
        out(_PLAIN_MARKUP.sub("", line))


def _render_validation(validation: Validation, out) -> None:
    out("")
    if validation.decisions:
        out("Decisions:")
        for decision in validation.decisions:
            out(f"  ? {decision}")
    if validation.warnings:
        out(f"Warnings ({len(validation.warnings)}):")
        for warning in validation.warnings:
            out(f"  ! {warning}")


def plan_from_file(path: str | Path) -> ImportPlan:
    """Load a saved plan, so a wizard run can be resumed non-interactively."""
    return ImportPlan.from_json(path)
