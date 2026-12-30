"""Command-line interface for the Hermes -> LunarWing Kawarimi adapter.

Two subcommands:

    inspect   read a Hermes agent and report what would migrate (read-only)
    import    same report, then import — DRY-RUN by default; --apply to write

Dry-run needs neither root nor a database. ``import --apply`` provisions a
tenant and writes to it, so it needs root on a LunarWing host.
"""

from __future__ import annotations

import argparse
import json
import re

from hermes_kawarimi import __version__
from hermes_kawarimi.config import ImportPlan, ImportPlanFormatError
from hermes_kawarimi.extract import extract, resolve_source
from hermes_kawarimi.mapper import map_agent
from hermes_kawarimi.model import MappedAgent, MappedSkill
from hermes_kawarimi.skills_install import (
    DEFAULT_MAX_ACTIVE_SKILLS,
    DEFAULT_MAX_CONTEXT_TOKENS,
    SkillInstallError,
    parse_installed_manifest,
    prompt_content,
    unreachable_reason,
)

# --------------------------------------------------------------------------- #
# Output (rich if available, plain otherwise — dry-run must work anywhere)
# --------------------------------------------------------------------------- #

try:
    from rich.console import Console

    _console = Console()

    def out(msg: str = "") -> None:
        _console.print(msg)

except Exception:  # rich not installed
    _MARKUP = re.compile(r"\[/?[a-zA-Z0-9 _#=]+\]")

    def out(msg: str = "") -> None:
        print(_MARKUP.sub("", str(msg)))


# --------------------------------------------------------------------------- #
# Reporting (shared by inspect and dry-run import)
# --------------------------------------------------------------------------- #


def _render_report(source: str, mapped: MappedAgent) -> None:
    counts = mapped.counts()
    out(f"[bold]Hermes agent:[/bold] {source}")
    out("")
    out("[bold]Would migrate:[/bold]")
    out(f"  memory documents : {counts['memory_docs']}")
    out(f"  conversations    : {counts['conversations']}")
    out(f"  messages         : {counts['messages']}")
    out(f"  agent jobs       : {counts['jobs']}")
    out(f"  job events       : {counts['job_events']}")
    out(f"  secrets          : {counts['secrets']}")
    out(f"  settings         : {counts['settings']}")
    out(f"  skills           : {counts['skills']}")
    out(f"  provider facts   : {counts['provider_facts']}")

    if mapped.provider_facts:
        out("")
        out("[bold]Memory providers[/bold] (facts -> memory_documents, one row each):")
        for provider in sorted(mapped.provider_facts):
            out(f"  - {provider}: {mapped.provider_facts[provider]} fact(s)")
        out("  [dim]Vectors are not imported; LunarWing re-embeds in-runtime.[/dim]")

    if mapped.memory_docs:
        out("")
        out("[bold]Memory documents[/bold] (path -> memory_documents):")
        for doc in mapped.memory_docs[:12]:
            out(f"  - {doc.path} ({len(doc.content)} chars)")
        if len(mapped.memory_docs) > 12:
            out(f"  … and {len(mapped.memory_docs) - 12} more")

    if mapped.secrets:
        out("")
        out("[bold]Secrets[/bold] (names only — values are never shown):")
        for secret in mapped.secrets:
            tag = f" [{secret.provider}]" if secret.provider else ""
            out(f"  - {secret.name}{tag}")

    if mapped.skills:
        _render_skills(mapped.skills)

    _render_workspace_copy(source, mapped)

    if mapped.warnings:
        out("")
        out("[bold yellow]Warnings:[/bold yellow]")
        for w in mapped.warnings[:20]:
            out(f"  ! {w}")
        if len(mapped.warnings) > 20:
            out(f"  … and {len(mapped.warnings) - 20} more")


# LunarWing's registry stops discovering after this many skills per directory
# (ic/src/skills/registry.rs: MAX_DISCOVERED_SKILLS).
LUNARWING_SKILL_CAP = 100


def _render_skills(skills: list[MappedSkill]) -> None:
    """Report how skills would land: flattening, caps, and per-skill risk."""
    out("")
    out("[bold]Skills[/bold] (Hermes skills/ -> LunarWing skills/<name>/):")

    flattened = [s for s in skills if "/" in s.source_rel]
    risky = [s for s in skills if s.warnings]
    with_sidecars = [s for s in skills if s.sidecar_count]
    budget_notes = [(s, _dry_run_unreachable(s)) for s in skills]
    warned = sum(1 for skill, note in budget_notes if skill.warnings or note)

    out(f"  total discovered  : {len(skills)}")
    out(f"  with sidecars     : {len(with_sidecars)}")
    out(f"  need flattening   : {len(flattened)}  (category dir dropped)")
    out(f"  with warnings     : {warned}")

    if len(skills) > LUNARWING_SKILL_CAP:
        over = len(skills) - LUNARWING_SKILL_CAP
        out("")
        out(
            f"  [bold red]CAP EXCEEDED[/bold red] — LunarWing discovers at most "
            f"{LUNARWING_SKILL_CAP} skills; [bold]{over}[/bold] would be silently "
            f"dropped."
        )
        out("  [dim]Raise MAX_DISCOVERED_SKILLS, split the skills root, or prune.[/dim]")

    if any(note for _, note in budget_notes):
        out("")
        out("  [bold yellow]Skill budget warnings (stock defaults):[/bold yellow]")
        for skill, note in budget_notes:
            if note:
                out(f"  ! {skill.source_rel} -> skills/{skill.name}/: {note}")
        out(
            "  [dim]SKILLS_MAX_CONTEXT_TOKENS affects only the native selector. "
            "For stock Engine V2, keep the declaration within its fixed budget. "
            "Shorten the prompt first if its estimate would exceed twice the new "
            "positive declaration.[/dim]"
        )

    out("")
    for skill, budget_note in budget_notes[:20]:
        mark = "!" if skill.warnings or budget_note else " "
        extras = []
        if "/" in skill.source_rel:
            extras.append("flatten")
        if skill.sidecar_count:
            extras.append(f"{skill.sidecar_count} sidecar(s)")
        if skill.keywords:
            extras.append(f"{len(skill.keywords)} kw")
        note = f"  [{', '.join(extras)}]" if extras else ""
        out(f" {mark} {skill.source_rel} -> skills/{skill.name}/{note}")

    if len(skills) > 20:
        out(f"   … and {len(skills) - 20} more")

    if risky:
        out("")
        out("[bold yellow]Skill translation notes:[/bold yellow]")
        shown = 0
        for skill in risky:
            for w in skill.warnings:
                if shown >= 25:
                    break
                out(f"  ! {skill.name}: {w}")
                shown += 1
        total = sum(len(s.warnings) for s in risky)
        if total > shown:
            out(f"  … and {total - shown} more")


def _render_workspace_copy(source: str, mapped: MappedAgent) -> None:
    """Report the plain files the copy phase would carry."""
    from pathlib import Path

    from hermes_kawarimi import workspace_files

    try:
        roots = workspace_files.source_roots(Path(source))
    except workspace_files.WorkspaceCopyError as exc:
        out("")
        out(f"[bold yellow]Workspace files:[/bold yellow] {exc}")
        return
    if not roots:
        return
    out("")
    out("[bold]Workspace files[/bold] (copied into <base>/workspace):")
    for root in roots:
        files = sum(1 for path in root.rglob("*") if path.is_file() and not path.is_symlink())
        out(f"  - {root} ({files} file(s))")
    out("  [dim]Row-owned names (SOUL.md, memories/, skills/, SQLite stores) and "
        "plaintext credentials are skipped.[/dim]")


def _dry_run_unreachable(skill: MappedSkill) -> str | None:
    """Preview the mapped skill under stock limits; flag unavailable checks."""
    body = prompt_content(skill.skill_md)
    if body is None:
        return "budget unchecked: could not parse mapped prompt"
    try:
        manifest = parse_installed_manifest(skill.skill_md)
    except SkillInstallError:
        # The extractor's flat fallback can succeed silently without PyYAML.
        return "budget unchecked: could not parse mapped frontmatter (PyYAML required)"
    return unreachable_reason(
        manifest,
        body,
        max_context_tokens=DEFAULT_MAX_CONTEXT_TOKENS,
        max_active_skills=DEFAULT_MAX_ACTIVE_SKILLS,
    )


def _extract_and_map(
    source: str | None,
    include_archived: bool = False,
    mem0_api_base: str = "",
) -> tuple[str, MappedAgent]:
    snap = extract(
        source, include_archived=include_archived, mem0_api_base=mem0_api_base
    )
    mapped = map_agent(snap)
    return snap.source_path, mapped


# --------------------------------------------------------------------------- #
# Subcommands
# --------------------------------------------------------------------------- #


def _cmd_inspect(args: argparse.Namespace) -> int:
    source_path, mapped = _extract_and_map(
        args.source,
        include_archived=getattr(args, "include_archived", False),
        mem0_api_base=getattr(args, "mem0_api_base", ""),
    )
    _render_report(source_path, mapped)
    return 0


def _cmd_wizard(args: argparse.Namespace) -> int:
    """Guided import: ask for every choice, validate, then run or save."""
    from hermes_kawarimi import wizard

    try:
        result = wizard.run_wizard(out=out)
    except KeyboardInterrupt:
        out("[yellow]cancelled[/yellow]")
        return 130

    if not result.validation.ok:
        out("")
        out("[red]Not running:[/red]")
        for error in result.validation.errors:
            out(f"  x {error}")
        return 2
    if not result.confirmed:
        out("")
        out("[bold cyan]Nothing written.[/bold cyan] Re-run with the saved plan to execute.")
        return 0

    args.source = result.plan.source
    args.tenant = result.plan.tenant
    args.apply = result.plan.apply
    args.start = result.plan.start
    args.force = result.plan.force
    args.mem0_api_base = result.plan.mem0_api_base
    args.include_archived = result.plan.include_archived
    return _cmd_import(args, plan=result.plan, mapped=result.mapped)


def _cmd_import(
    args: argparse.Namespace,
    *,
    plan: ImportPlan | None = None,
    mapped: MappedAgent | None = None,
) -> int:
    if plan is None:
        try:
            plan = _plan_from_args(args)
        except (ImportPlanFormatError, OSError, ValueError) as exc:
            out(f"[red]error:[/red] {exc}")
            return 2
        err = plan.validate()
        if err:
            out(f"[red]error:[/red] {err}")
            return 2

        source_path, mapped = _extract_and_map(
            plan.source or None,
            include_archived=plan.include_archived,
            mem0_api_base=plan.mem0_api_base,
        )
    else:
        # The wizard already extracted, mapped and validated this agent;
        # redoing it would double the work and could drift from what the
        # operator confirmed.
        source_path = resolve_source(plan.source or None)
    _render_report(source_path, mapped)
    out("")
    out(f"[bold]Target tenant:[/bold] {plan.tenant}  (owner scope = tenant)")

    if args.save:
        plan.to_json(args.save)
        out(f"[dim]saved import plan -> {args.save}[/dim]")

    if not plan.apply:
        out("")
        out("[bold cyan]DRY RUN[/bold cyan] — no changes made. Planned steps on --apply:")
        for step in _planned_steps(plan):
            out(f"  {step}")
        out("")
        out("Re-run with [bold]--apply[/bold] (as root on a LunarWing host) to execute.")
        return 0

    # Live path — import lazily so dry-run never needs psycopg2/root.
    from hermes_kawarimi import loader

    try:
        loader.preflight(plan)
    except loader.ImportError_ as exc:
        out(f"[red]error:[/red] {exc}")
        return 1

    out("")
    out("[bold]Applying…[/bold]")
    result = loader.run_import(plan, mapped, on_output=lambda line: out(f"  [dim]{line}[/dim]"))

    out("")
    if result.ok:
        state = "STAGED (stopped)" if result.staged else "STARTED"
        out(f"[bold green]Import complete[/bold green] — tenant '{plan.tenant}' is {state}.")
        out(f"  wrote: {result.counts}")
        if result.staged:
            out(f"  start it with: sudo lunarwing-mt-admin.sh start-tenant {plan.tenant}")
    else:
        out(f"[red]Import failed:[/red] {result.error or 'see phase output above'}")
    for w in result.warnings:
        out(f"  [yellow]! {w}[/yellow]")
    if not result.ok:
        out("")
        out(f"[dim]Rollback: sudo lunarwing-mt-admin.sh remove-tenant {plan.tenant}[/dim]")
    return 0 if result.ok else 1


def _planned_steps(plan: ImportPlan) -> list[str]:
    final = f"start-tenant {plan.tenant}" if plan.start else "leave STAGED (stopped)"
    backend = "libSQL file" if plan_uses_libsql(plan) else "PostgreSQL"
    return [
        f"1. add-tenant {plan.tenant} --no-health (+ workers) + build-tenant + install-wasm",
        "2. start-tenant (create DB schema via migrations)",
        "3. stop-writers (verified writer quiescence) then stop-tenant",
        f"4. populate memory_documents / conversations / agent_jobs / settings "
        f"+ encrypt secrets + regenerate chunk embeddings ({backend})",
        "5. install skills + copy workspace files",
        f"6. {final}",
    ]


def plan_uses_libsql(plan: ImportPlan) -> bool:
    """True when the tenant env names a libSQL backend.

    The backend lives in the tenant's env file, which only exists after
    provisioning, so this is a best-effort read used for the dry-run wording
    only — the loader resolves it authoritatively.
    """
    if not plan.tenant:
        return False
    try:
        from lunarwing_mt_onboard import secrets_ops

        env = secrets_ops.parse_tenant_env(plan.tenant)
    except Exception:  # not provisioned, no root, no mt-admin
        return False
    backend = (env.get("DATABASE_BACKEND") or "postgres").strip().lower()
    return backend in ("libsql", "turso", "sqlite")


def _plan_from_args(args: argparse.Namespace) -> ImportPlan:
    if args.resume:
        plan = ImportPlan.from_json(args.resume)
    else:
        plan = ImportPlan()
    if args.source:
        plan.source = args.source
    if args.tenant:
        plan.tenant = args.tenant
    plan.apply = plan.apply or bool(args.apply)
    plan.start = plan.start or bool(args.start)
    plan.force = plan.force or bool(args.force)
    plan.docker_group = plan.docker_group or bool(args.docker_group)
    plan.with_pebble = plan.with_pebble or bool(args.with_pebble)
    plan.with_opencode = plan.with_opencode or bool(args.with_opencode)
    plan.with_kimi = plan.with_kimi or bool(args.with_kimi)
    plan.with_toolchains = plan.with_toolchains or bool(args.with_toolchains)
    plan.with_vision = plan.with_vision or bool(args.with_vision)
    plan.include_archived = plan.include_archived or bool(args.include_archived)
    if args.tensorzero_url:
        plan.tensorzero_url = args.tensorzero_url
    if args.llm_model:
        plan.llm_model = args.llm_model
    if getattr(args, "mem0_api_base", ""):
        plan.mem0_api_base = args.mem0_api_base
    copy_dirs = [d for d in getattr(args, "copy_dirs", []) if d and d.strip()]
    if copy_dirs:
        plan.copy_dirs = json.dumps(copy_dirs)
    return plan


# --------------------------------------------------------------------------- #
# argparse wiring
# --------------------------------------------------------------------------- #


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="hermes_kawarimi",
        description="Import a Hermes agent into a LunarWing tenant (Kawarimi adapter).",
    )
    parser.add_argument("--version", action="version", version=f"%(prog)s {__version__}")
    sub = parser.add_subparsers(dest="command", required=True)

    insp = sub.add_parser("inspect", help="report what would migrate (read-only)")
    insp.add_argument("--source", help="Hermes home dir (default: $HERMES_HOME or ~/.hermes)")
    insp.add_argument(
        "--include-archived",
        action="store_true",
        help="also import retired skills from dot-dirs (.archive/, ...)",
    )
    insp.add_argument(
        "--mem0-api-base",
        default="",
        help="read an API-backed Mem0 store from this base URL "
        "(default: no API read; the home's own MEM0_HOST is never used)",
    )
    insp.set_defaults(func=_cmd_inspect)

    imp = sub.add_parser("import", help="import a Hermes agent (dry-run unless --apply)")
    imp.add_argument("--source", help="Hermes home dir (default: $HERMES_HOME or ~/.hermes)")
    imp.add_argument("--tenant", help="target LunarWing tenant name (also the owner scope)")
    imp.add_argument("--apply", action="store_true", help="execute (default: dry-run)")
    imp.add_argument("--start", action="store_true", help="start the tenant after import")
    imp.add_argument("--force", action="store_true", help="reuse an existing tenant name")
    imp.add_argument("--docker-group", action="store_true", help="pass --docker-group to add-tenant")
    imp.add_argument("--with-pebble", action="store_true")
    imp.add_argument("--with-opencode", action="store_true")
    imp.add_argument("--with-kimi", action="store_true")
    imp.add_argument("--with-toolchains", action="store_true", help="pass --with-toolchains to build-tenant")
    imp.add_argument("--with-vision", action="store_true", help="unsupported by mt-admin — will fail in preflight")
    imp.add_argument("--tensorzero-url", default="")
    imp.add_argument("--llm-model", default="")
    imp.add_argument("--save", help="write the resolved import plan to this JSON file")
    imp.add_argument("--resume", help="load an import plan from this JSON file")
    imp.add_argument(
        "--include-archived",
        action="store_true",
        help="also import retired skills from dot-dirs (.archive/, ...)",
    )
    imp.add_argument(
        "--mem0-api-base",
        default="",
        help="read an API-backed Mem0 store from this base URL "
        "(default: no API read; the home's own MEM0_HOST is never used)",
    )
    imp.add_argument(
        "--copy-dir",
        action="append",
        default=[],
        dest="copy_dirs",
        help="extra source directory to copy into the tenant workspace (repeatable)",
    )
    imp.set_defaults(func=_cmd_import)

    wiz = sub.add_parser(
        "wizard", help="guided import: ask for every choice, validate, then run or save"
    )
    wiz.add_argument("--source", help="pre-fill the Hermes home directory")
    wiz.add_argument("--tenant", help="pre-fill the target tenant name")
    wiz.add_argument("--apply", action="store_true", help="pre-fill: execute instead of dry-run")
    wiz.add_argument("--start", action="store_true", help="pre-fill: start after import")
    wiz.add_argument("--force", action="store_true", help="pre-fill: reuse an existing tenant")
    wiz.add_argument("--mem0-api-base", default="", help="pre-fill the Mem0 API base URL")
    wiz.add_argument("--save", help="write the resolved import plan to this JSON file")
    wiz.add_argument("--resume", help="load an import plan from this JSON file")
    wiz.add_argument("--include-archived", action="store_true")
    wiz.add_argument(
        "--copy-dir",
        action="append",
        default=[],
        dest="copy_dirs",
        help="extra source directory to copy (repeatable)",
    )
    wiz.set_defaults(func=_cmd_wizard)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.func(args))
