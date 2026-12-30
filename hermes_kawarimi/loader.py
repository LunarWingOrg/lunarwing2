"""The ``--apply`` path: provision a fresh tenant and populate it.

Sequence (race-free, mirrors the export model where the daemon is stopped but
PostgreSQL stays up):

    1. add-tenant --no-health  + build-tenant + install-wasm   (empty tenant)
    2. start-tenant            -> daemon runs migrations + onboard = SCHEMA
    3. stop-writers            -> verified writer quiescence (WI#133/#134)
    4. stop-tenant             -> daemon down (mt-admin stop-tenant also stops
       start-pg                PostgreSQL, so bring PG back up PG-only; the
                                  daemon stays down)
    5. populate                -> INSERT rows + encrypt secrets, no daemon racing
    6. start-tenant (if --start) else leave STAGED (daemon stopped, data in
       place; PG left running, mirroring import-tenant.sh's staged state)

Why stop-writers before stop-tenant: on OpenRC a container with a restart
policy (or a -sup babysitter still registered) can be respawned by the runtime
after stop-tenant's stop calls. stop-writers verifies quiescence with
tenant_writers_active and fails if any writer survived, so the populate step
can never run against a tenant whose sidecars/workers are still writing.
stop-tenant performs the same verification itself (WI#133/#134); since WI#137
both paths poll the check over a bounded window because supervise-daemon
teardown is asynchronous.

Why start-then-stop for the schema: LunarWing creates its schema via the
daemon's refinery runner at first boot (``ic/src/app.rs`` run_migrations +
auto-onboard). ``V1__initial.sql`` uses bare ``CREATE TABLE`` (not
``IF NOT EXISTS``), so hand-applying SQL would collide with refinery's own run.
Letting the daemon create the schema is the only safe path.

Every row is written under the tenant's ``LUNARWING_OWNER_ID`` (read from its
env after provisioning), so owner-scope continuity is inherent — no pg_restore,
no rekey, none of the KAWARIMI-OWNER-SCOPE-CONTINUITY silent-empty hazard.

Live writes only happen here (behind ``--apply``); the CLI renders a dry-run
report without calling this module.
"""

from __future__ import annotations

import os
import time
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path

from hermes_kawarimi import extract, libsql_store, workspace_files
from hermes_kawarimi.config import ImportPlan
from hermes_kawarimi.embeddings import (
    EmbeddingError,
    EmbeddingSettings,
    chunk_document,
    embed_batch,
    is_search_indexable_path,
    settings_from_env,
)
from hermes_kawarimi.model import (
    MappedAgent,
    MappedConversation,
    MappedJob,
    MappedMemoryDoc,
    MappedMessage,
)
from hermes_kawarimi.skills_install import (
    SkillInstallError,
    compare_fields,
    effective_budget,
    install_skills,
    parse_installed_manifest,
    prompt_content,
    source_manifest,
    unreachable_reason,
    verify_selection,
)
from hermes_kawarimi.tool_transcript import ASSISTANT_ROLE, TOOL_CALLS_ROLE, TOOL_ROLE, USER_ROLE
from lunarwing_mt_onboard import secrets_ops
from lunarwing_mt_onboard.provisioner import (
    PhaseResult,
    ensure_mt_admin,
    run_command,
)

OutputCb = "object"  # callable[[str], None] | None; kept loose to avoid import churn

_SCHEMA_SENTINEL_TABLE = "memory_documents"
_SCHEMA_POLL_INTERVAL = 2.0


def _schema_wait_seconds() -> int:
    """Configurable via KAWARIMI_SCHEMA_WAIT_SECONDS env (default 90)."""
    raw = os.environ.get("KAWARIMI_SCHEMA_WAIT_SECONDS", "").strip()
    if raw:
        try:
            val = int(raw)
            if val > 0:
                return val
        except ValueError:
            pass
    return 90


@dataclass
class ImportResult:
    phases: list[PhaseResult] = field(default_factory=list)
    counts: dict[str, int] = field(default_factory=dict)
    warnings: list[str] = field(default_factory=list)
    staged: bool = True  # True => tenant left stopped (not started)
    error: str | None = None
    # Per-skill selection checks: installed file vs source, one message that
    # must select the skill and one that must not.
    skill_checks: list[dict[str, object]] = field(default_factory=list)

    @property
    def ok(self) -> bool:
        return self.error is None and all(p.ok for p in self.phases)


class ImportError_(Exception):
    """Raised for a precondition failure before any tenant is provisioned."""


# --------------------------------------------------------------------------- #
# Preconditions
# --------------------------------------------------------------------------- #


def preflight(plan: ImportPlan) -> None:
    """Fail fast (before provisioning) on anything we can check up front."""
    if os.geteuid() != 0:
        raise ImportError_(
            "must run as root (sudo): provisioning + tenant env/DB need root"
        )
    if not secrets_ops.ensure_dependencies():
        raise ImportError_(
            "missing dependencies: pip install cryptography psycopg2-binary"
        )
    err = plan.validate()
    if err:
        raise ImportError_(err)
    if plan.tenant in secrets_ops.list_tenants() and not plan.force:
        raise ImportError_(
            f"tenant '{plan.tenant}' already exists — pass --force to reuse it"
        )
    if plan.with_vision:
        raise ImportError_(
            "--with-vision is not supported by mt-admin add-tenant/build-tenant; "
            "vision provisioning must be done manually after import"
        )


# --------------------------------------------------------------------------- #
# Orchestration
# --------------------------------------------------------------------------- #


def run_import(
    plan: ImportPlan,
    mapped: MappedAgent,
    *,
    on_output=None,
) -> ImportResult:
    """Provision + populate. Assumes ``preflight`` already passed."""
    result = ImportResult(warnings=list(mapped.warnings))
    mt = ensure_mt_admin()

    def phase(args: list[str]) -> bool:
        pr = run_command(args, on_output=on_output)
        result.phases.append(pr)
        return pr.ok

    # 1. provision an empty tenant
    if not phase(_add_tenant_args(mt, plan)):
        result.error = "add-tenant failed"
        return result
    if not phase([mt, "build-tenant", plan.tenant, "--with-wasm", *_worker_flags(plan), *_build_flags(plan)]):
        result.error = "build-tenant failed"
        return result
    # Required, mirroring import-tenant.sh (set -e aborts there on failure):
    # a tenant missing its WASM artifacts boots with silently absent channels.
    if not phase([mt, "install-wasm", plan.tenant]):
        result.error = "install-wasm failed"
        return result

    # Env (DATABASE_URL / SECRETS_MASTER_KEY / LUNARWING_OWNER_ID) exists now.
    try:
        env = secrets_ops.parse_tenant_env(plan.tenant)
    except OSError as exc:
        result.error = f"could not read tenant env after add-tenant: {exc}"
        return result
    env_error = _check_tenant_env(env)
    if env_error:
        result.error = env_error
        return result
    master_key = env["SECRETS_MASTER_KEY"]
    owner_id = env["LUNARWING_OWNER_ID"]
    backend = _backend(env)

    # 2. create the schema by booting the daemon once, then 3. quiesce writers,
    # 4. stop the tenant and bring the database back alone.
    quiesce_error = _quiesce_for_populate(mt, plan, env, backend, phase, result)
    if quiesce_error:
        result.error = quiesce_error
        return result
    # This import owns the PG-only start until a successful result deliberately
    # leaves the tenant staged or hands over to start-tenant. A libSQL tenant
    # has no PostgreSQL to own: its file is written directly.
    postgres_owned = backend == "postgres"
    try:
        populate_error = _populate_and_install(
            env, plan, mapped, result, backend, master_key, owner_id
        )
        if populate_error:
            result.error = populate_error
            return result

        # 5. cut over or stage
        if plan.start:
            if not phase([mt, "start-tenant", plan.tenant]):
                result.error = "start-tenant failed (after populate)"
                return result
            result.staged = False
        else:
            result.staged = True
        postgres_owned = False
        return result
    finally:
        if postgres_owned:
            _stop_owned_postgres(mt, plan.tenant, result, on_output)


def _quiesce_for_populate(
    mt: str,
    plan: ImportPlan,
    env: dict[str, str],
    backend: str,
    phase,
    result: ImportResult,
) -> str | None:
    """Reach the populate window; return why it could not be reached, or None.

    stop-writers verifies writer quiescence (tenant_writers_active) and fails if
    any writer survived — without it, OpenRC restart policies / -sup babysitters
    can respawn writer containers during the populate window (WI#133/#134).
    stop-tenant performs the same verification itself; since WI#137 both paths
    poll over a bounded window (supervise-daemon teardown is asynchronous).

    mt-admin's stop-tenant also stops PostgreSQL, so a PostgreSQL tenant needs
    PG brought back up alone (daemon stays down) for populate to connect with
    nothing racing. A libSQL tenant has no PostgreSQL to bring back.
    """
    if not phase([mt, "start-tenant", plan.tenant]):
        return "start-tenant failed (needed to create the DB schema)"
    try:
        _wait_for_schema(env, backend)
    except (TimeoutError, ValueError) as exc:
        return str(exc)
    if not phase([mt, "stop-writers", plan.tenant]):
        return "stop-writers failed (writers must be quiesced before populate)"
    if not phase([mt, "stop-tenant", plan.tenant]):
        return "stop-tenant failed (before populate)"
    if backend == "postgres" and not phase([mt, "start-pg", plan.tenant]):
        return "start-pg failed (populate needs PostgreSQL up, daemon down)"
    return None


def _backend(env: dict[str, str]) -> str:
    """``postgres`` or ``libsql`` — ``DatabaseBackend`` accepts a few aliases."""
    raw = (env.get("DATABASE_BACKEND") or "postgres").strip().lower()
    return "libsql" if raw in ("libsql", "turso", "sqlite") else raw


def _check_tenant_env(env: dict[str, str]) -> str | None:
    """Return why this tenant cannot be populated, or ``None`` when it can."""
    backend = _backend(env)
    if backend not in ("postgres", "libsql"):
        return (
            f"DATABASE_BACKEND={backend} is neither postgres nor libsql — "
            "leaving the tenant provisioned but unpopulated"
        )
    for key in ("SECRETS_MASTER_KEY", "LUNARWING_OWNER_ID"):
        if not env.get(key):
            return f"tenant env missing {key} after provisioning"
    if backend == "postgres":
        if not env.get("DATABASE_URL"):
            return "tenant env missing DATABASE_URL after provisioning"
        return None
    try:
        path = libsql_store.resolve_path(env)
    except ValueError as exc:
        return f"libsql tenant env is unusable: {exc}"
    if libsql_store.remote_replica_requested(env):
        return (
            "LIBSQL_URL is set: a remote replica is only populated if the daemon "
            "is built with the libsql-remote-replica feature, which this importer "
            "cannot verify — leaving the tenant provisioned but unpopulated"
        )
    if not path.is_absolute():
        return f"libsql path {path} is not absolute"
    return None


def _populate_and_install(
    env: dict[str, str],
    plan: ImportPlan,
    mapped: MappedAgent,
    result: ImportResult,
    backend: str,
    master_key: str,
    owner_id: str,
) -> str | None:
    """Write rows, secrets and skills while the daemon is down. Returns an error."""
    embeddings = settings_from_env(env)
    if not embeddings.usable and embeddings.enabled:
        result.warnings.append(f"embeddings not regenerated at import: {embeddings.unsupported}")
    try:
        if backend == "libsql":
            counts = _populate_libsql(env, owner_id, mapped, embeddings, result)
        else:
            counts = _populate(
                env["DATABASE_URL"],
                owner_id,
                mapped,
                embeddings=embeddings,
                warnings=result.warnings,
            )
            result.counts = counts  # set before _insert_secrets adds counts["secrets"]
            _insert_secrets(env["DATABASE_URL"], master_key, owner_id, mapped, result)
    except Exception as exc:  # psycopg2 / sqlite / crypto errors
        return f"populate failed: {exc}"

    # Still daemon-down, so discovery cannot race a half-written skill tree.
    _install_skills(env, plan, mapped, result)
    _copy_workspace_files(env, plan, result)
    return None


def _copy_workspace_files(
    env: dict[str, str], plan: ImportPlan, result: ImportResult
) -> None:
    """Copy the agent's plain workspace files into the tenant's workspace.

    A refused root or a failed file is a warning, never a hard error: the rows
    are already committed, and the report has to say what did not land rather
    than abort a populated tenant.
    """
    home = extract.resolve_source(plan.source or None)
    try:
        roots = workspace_files.source_roots(home, plan.copy_dir_list())
    except workspace_files.WorkspaceCopyError as exc:
        result.warnings.append(f"workspace files not copied: {exc}")
        return
    if not roots:
        return

    destination = workspace_files.destination_root(env, plan.tenant)
    try:
        reports = workspace_files.copy_roots(roots, destination, owner=plan.tenant)
    except workspace_files.WorkspaceCopyError as exc:
        result.warnings.append(f"workspace files not copied: {exc}")
        return

    result.counts["workspace_files"] = sum(r.files_copied for r in reports)
    result.counts["workspace_bytes"] = sum(r.bytes_copied for r in reports)
    for report in reports:
        result.warnings.extend(f"workspace: {w}" for w in report.warnings)
        result.warnings.extend(
            f"workspace: skipped {entry}" for entry in report.skipped[:20]
        )
        if len(report.skipped) > 20:
            result.warnings.append(
                f"workspace: … and {len(report.skipped) - 20} more skipped entries"
            )


def _populate_libsql(
    env: dict[str, str],
    owner_id: str,
    mapped: MappedAgent,
    embeddings: EmbeddingSettings,
    result: ImportResult,
) -> dict[str, int]:
    """Write rows and secrets into a libSQL tenant's database file."""
    path = libsql_store.resolve_path(env)
    counts = libsql_store.populate(
        path, owner_id, mapped, embeddings=embeddings, warnings=result.warnings
    )
    result.counts = counts
    stored, warnings = libsql_store.insert_secrets(path, env["SECRETS_MASTER_KEY"], owner_id, mapped)
    result.counts["secrets"] = stored
    result.warnings.extend(warnings)
    return counts


# --------------------------------------------------------------------------- #
# Skills
# --------------------------------------------------------------------------- #


def _skills_dir(env: dict[str, str], plan: ImportPlan) -> Path:
    """Resolve the tenant's Trusted skills directory the way the daemon does.

    ``ic/src/config/skills.rs`` reads ``SKILLS_DIR`` first and otherwise uses
    ``<LUNARWING_BASE_DIR>/skills``; mt-admin sets ``LUNARWING_BASE_DIR`` to the
    tenant state dir.
    """
    explicit = (env.get("SKILLS_DIR") or "").strip()
    if explicit:
        return Path(explicit)
    base = (env.get("LUNARWING_BASE_DIR") or "").strip()
    if base:
        return Path(base) / "skills"
    return Path(f"/home/{plan.tenant}/lunarwing/state/skills")


def _install_skills(
    env: dict[str, str], plan: ImportPlan, mapped: MappedAgent, result: ImportResult
) -> None:
    """Install mapped skills and verify each installed file against its source.

    A rejected destination or a failed selection check is a warning, never a
    hard error: the rest of the import is already committed, and the report
    has to say what did not land rather than abort a populated tenant.
    """
    if not mapped.skills:
        return

    skills_dir = _skills_dir(env, plan)
    try:
        report = install_skills(mapped.skills, skills_dir, owner=plan.tenant)
    except SkillInstallError as exc:
        result.warnings.append(f"skills not installed: {exc}")
        return

    result.counts["skills"] = len(report.installed)
    result.counts["skill_files"] = sum(i.files_written for i in report.installed)
    result.warnings.extend(report.warnings)
    result.warnings.extend(f"skill not installed: {r}" for r in report.rejected)

    max_active, max_tokens = effective_budget(env)
    invalid = []
    if max_active is None:
        invalid.append("SKILLS_MAX_ACTIVE")
    if max_tokens is None:
        invalid.append("SKILLS_MAX_CONTEXT_TOKENS")
    if invalid:
        result.warnings.append(
            f"native skill budget indeterminate: invalid {', '.join(invalid)}; "
            "the daemon requires unsigned decimal integers"
        )
    for installed in report.installed:
        _verify_installed_skill(
            installed.name,
            installed.path,
            mapped,
            result,
            max_active_skills=max_active,
            max_context_tokens=max_tokens,
        )


def _verify_installed_skill(
    name: str,
    path: str,
    mapped: MappedAgent,
    result: ImportResult,
    *,
    max_active_skills: int | None,
    max_context_tokens: int | None,
) -> None:
    """Re-read the installed SKILL.md and score it against the Hermes source.

    The comparison is source -> installed, never mapped -> installed: scoring
    the text this importer just wrote only proves the write round-tripped, so a
    lossy translation would pass every check. ``source_frontmatter`` carries the
    original Hermes frontmatter for exactly this comparison.

    Discovery and selection budgets depend only on the installed file and
    tenant settings. They can be checked even without source frontmatter.
    """
    source = next((s for s in mapped.skills if s.name == name), None)
    frontmatter = source.source_frontmatter if source else None
    if not frontmatter:
        result.warnings.append(
            f"{name}: no original Hermes frontmatter available — "
            f"installed skill could not be compared against its source"
        )
    try:
        installed_text = Path(path, "SKILL.md").read_text(encoding="utf-8")
        on_disk = parse_installed_manifest(installed_text)
    except (OSError, UnicodeDecodeError, SkillInstallError) as exc:
        result.warnings.append(
            f"{name}: could not re-read installed SKILL.md; budget unchecked: {exc}"
        )
        return

    checks = []
    differences = []
    if frontmatter:
        original = source_manifest(frontmatter)
        checks = verify_selection(original, on_disk, _probe_messages(original))
        differences = compare_fields(original, on_disk)
    unreachable = _unreachable_note(installed_text, on_disk, max_active_skills, max_context_tokens)
    result.skill_checks.append(
        {
            "name": name,
            "path": path,
            "source_compared": bool(frontmatter),
            "field_differences": differences,
            "native_limits_valid": max_active_skills is not None and max_context_tokens is not None,
            "unreachable": unreachable,
            "checks": [
                {
                    "message": c.message,
                    "expect_match": c.expect_match,
                    "source_score": c.source_score,
                    "installed_score": c.installed_score,
                    "ok": c.ok,
                }
                for c in checks
            ],
        }
    )
    for check in checks:
        if not check.ok:
            result.warnings.append(
                f"{name}: selection differs after install for {check.message!r} "
                f"(source {check.source_score}, installed {check.installed_score})"
            )
    for difference in differences:
        result.warnings.append(f"{name}: field differs after install — {difference}")
    if unreachable:
        result.warnings.append(f"{name}: installed skill — {unreachable}")


def _unreachable_note(
    installed_text: str,
    manifest: dict,
    max_active_skills: int | None,
    max_context_tokens: int | None,
) -> str | None:
    """Check the installed prompt independently of the source comparison."""
    body = prompt_content(installed_text)
    if body is None:
        return "budget unchecked: could not parse installed prompt"
    return unreachable_reason(
        manifest,
        body,
        max_context_tokens=max_context_tokens,
        max_active_skills=max_active_skills,
    )


def _probe_messages(manifest: dict) -> list[tuple[str, bool]]:
    """One message that must select the skill and one that must not.

    The veto probe only exists when the source actually declares an exclusion —
    a skill with no veto has nothing to prove there. The positive probe uses a
    keyword that does not contain an exclusion substring: reusing
    ``keywords[0]`` when it does would make the "must select" probe fail for a
    reason that has nothing to do with the import.
    """
    activation = manifest.get("activation") or {}
    if not isinstance(activation, dict):
        activation = {}
    keywords = [str(k) for k in activation.get("keywords") or []]
    excludes = [str(e) for e in activation.get("exclude_keywords") or []]

    positive = next(
        (kw for kw in keywords if not any(e and e in kw for e in excludes)),
        None,
    )
    probes: list[tuple[str, bool]] = []
    if positive:
        probes.append((f"please use {positive} now", True))
    if excludes:
        probes.append((f"please use {positive or 'it'} {excludes[0]}", False))
    return probes


def _stop_owned_postgres(
    mt: str,
    tenant: str,
    result: ImportResult,
    on_output=None,
) -> None:
    """Best-effort cleanup without replacing the original import failure."""
    try:
        cleanup = run_command([mt, "stop-pg", tenant], on_output=on_output)
        result.phases.append(cleanup)
        if not cleanup.ok:
            result.warnings.append(
                "stop-pg cleanup failed after import failure; "
                "PostgreSQL may still be running"
            )
    except Exception as exc:
        result.warnings.append(
            f"stop-pg cleanup raised after import failure: {exc}; "
            "PostgreSQL may still be running"
        )


def _add_tenant_args(mt: str, plan: ImportPlan) -> list[str]:
    args = [mt, "add-tenant", plan.tenant, "--no-health"]
    if plan.docker_group:
        args.append("--docker-group")
    if plan.tensorzero_url:
        args.extend(["--tensorzero-url", plan.tensorzero_url])
    if plan.llm_model:
        args.extend(["--llm-model", plan.llm_model])
    args.extend(_worker_flags(plan))
    return args


def _worker_flags(plan: ImportPlan) -> list[str]:
    flags: list[str] = []
    if plan.with_pebble:
        flags.append("--with-pebble")
    if plan.with_opencode:
        flags.append("--with-opencode")
    if plan.with_kimi:
        flags.append("--with-kimi")
    return flags


def _build_flags(plan: ImportPlan) -> list[str]:
    """Flags that build-tenant accepts but add-tenant does not."""
    flags: list[str] = []
    if plan.with_toolchains:
        flags.append("--with-toolchains")
    return flags


# --------------------------------------------------------------------------- #
# Schema wait + populate
# --------------------------------------------------------------------------- #


def _wait_for_schema(env: dict[str, str], backend: str) -> None:
    """Poll until the core schema exists (daemon migrations finished)."""
    if backend == "libsql":
        libsql_store.wait_for_schema(
            libsql_store.resolve_path(env), _schema_wait_seconds()
        )
        return

    import psycopg2

    db_url = env["DATABASE_URL"]
    wait_seconds = _schema_wait_seconds()
    deadline = time.monotonic() + wait_seconds
    last_exc: Exception | None = None
    while time.monotonic() < deadline:
        try:
            conn = psycopg2.connect(db_url)
            try:
                cur = conn.cursor()
                cur.execute("SELECT to_regclass(%s)", (f"public.{_SCHEMA_SENTINEL_TABLE}",))
                row = cur.fetchone()
                if row and row[0] is not None:
                    return
            finally:
                conn.close()
        except Exception as exc:  # DB not ready yet
            last_exc = exc
        time.sleep(_SCHEMA_POLL_INTERVAL)
    raise TimeoutError(
        f"schema table '{_SCHEMA_SENTINEL_TABLE}' did not appear within "
        f"{wait_seconds}s after start-tenant"
        + (f" (last error: {last_exc})" if last_exc else "")
    )


def _retired_row_ids(conv: MappedConversation) -> list[str]:
    """Ids of consumed results and obsolete raw call rows (WI#1263).

    Use the mapper's own ids to identify rows from earlier imports of the
    same source messages. The delete also checks the conversation id.
    """
    from hermes_kawarimi.mapper import message_row_id

    session_id = conv.metadata.get("hermes_session_id")
    if not session_id:
        return []
    return [message_row_id(session_id, mid) for mid in conv.retired_message_ids]


def _prior_message_orders(cur, conv: MappedConversation) -> dict[datetime, dict[str, int]]:
    """Lock the whole timestamp before upserts obscure which rows are new."""
    if not conv.metadata.get("hermes_session_id"):
        return {}
    # Only a call or its separately retained result can reappear on repair.
    tool_times = {
        msg.created_at for msg in conv.messages if msg.role in (TOOL_CALLS_ROLE, TOOL_ROLE)
    }
    counts = Counter(msg.created_at for msg in conv.messages if msg.created_at in tool_times)
    ties: dict[datetime, dict[str, int]] = {
        ts: {} for ts, count in counts.items() if count > 1
    }
    if not ties:
        return {}
    cur.execute(
        "SELECT id::text, created_at, write_order FROM conversation_messages "
        "WHERE conversation_id = %s AND created_at = ANY(%s::timestamptz[]) "
        "ORDER BY created_at, write_order FOR UPDATE",
        (conv.id, list(ties)),
    )
    for row_id, timestamp, order in cur.fetchall():
        ties[timestamp][row_id] = order
    return ties


def _fit_message_orders(
    current: list[int], freed: list[int], lower: int, upper: int
) -> list[int]:
    """Keep source order within [lower, upper), reusing consumed result slots."""
    if lower <= current[0] and current[-1] < upper and current == sorted(current):
        return current
    if upper - lower < len(current):
        raise RuntimeError(
            "Cannot repair tied Hermes messages: no room without crossing a native "
            "message. Check the source timestamps before retrying the import."
        )
    slots = sorted(freed + [order for order in current if lower <= order < upper])
    if len(slots) >= len(current):
        return slots[:len(current)]

    # Without a result slot, use gaps near the existing rows. Cap each
    # position to leave space for all remaining rows before the next native
    # message. The leading interval may extend below the first identity.
    if slots:
        lower = max(lower, slots[0] - (len(current) - len(slots)))
    orders = []
    for index, order in enumerate(current):
        latest = upper - (len(current) - index)
        preferred = order if order < upper else lower
        target = max(lower, min(preferred, latest))
        orders.append(target)
        lower = target + 1
    return orders


def _messages_by_interval(
    group: list[tuple[MappedMessage, int]], anchors: dict[str, int], last_interval: int
) -> dict[int, list[tuple[MappedMessage, int]]]:
    """Keep each imported tool exchange in the interval containing its question."""
    # A newly restored call belongs with the preceding source row. A leading
    # omission has only the following row to anchor it. A fresh import appends.
    interval = next((anchors[msg.id] for msg, _ in group if msg.id in anchors), last_interval)
    intervals: dict[int, list[tuple[MappedMessage, int]]] = defaultdict(list)
    tool_exchange = False
    for index, (msg, order) in enumerate(group):
        position = anchors.get(msg.id, interval)
        if position < interval:
            raise RuntimeError("Cannot reorder tied Hermes messages across a native message")
        # A prior repair may already have displaced the source answer past a
        # native question. The original user → calls → answer sequence tells
        # us where it belongs. Stop at the first answer or unrelated row.
        if msg.role == USER_ROLE:
            tool_exchange = (
                msg.id in anchors
                and index + 1 < len(group)
                and group[index + 1][0].role == TOOL_CALLS_ROLE
            )
        elif tool_exchange and msg.role in (TOOL_CALLS_ROLE, TOOL_ROLE, ASSISTANT_ROLE):
            position = interval
            tool_exchange = msg.role != ASSISTANT_ROLE
        else:
            tool_exchange = False
        interval = position
        intervals[interval].append((msg, order))
    return intervals


def _misordered_messages(
    group: list[tuple[MappedMessage, int]], prior: dict[str, int], retired: set[str]
) -> list[tuple[MappedMessage, int]]:
    """Plan moves only for imported rows, using the pre-import native boundaries."""
    imported = {msg.id for msg, _ in group}
    if len(imported) != len(group) or not imported.isdisjoint(retired):
        raise RuntimeError("Cannot reconcile duplicate Hermes message ids at a tied timestamp")
    # The snapshot is in write_order. Native rows partition it into intervals;
    # a consumed result frees a slot only in its own interval.
    boundaries = []
    anchors = {}
    freed: dict[int, list[int]] = defaultdict(list)
    for key, order in prior.items():
        if key in imported:
            anchors[key] = len(boundaries)
        elif key in retired:
            freed[len(boundaries)].append(order)
        else:
            boundaries.append(order)

    moves = []
    intervals = _messages_by_interval(group, anchors, len(boundaries))
    for interval, rows in intervals.items():
        # V29 write_order is a signed BIGINT. Both native endpoints are excluded.
        lower = boundaries[interval - 1] + 1 if interval else -(1 << 63)
        upper = boundaries[interval] if interval < len(boundaries) else 1 << 63
        orders = _fit_message_orders([order for _, order in rows], freed[interval], lower, upper)
        for (msg, old), new in zip(rows, orders):
            if old != new:
                moves.append((msg, new))
    return moves


def _write_messages(cur, conv: MappedConversation) -> None:
    """Upsert, retire consumed rows and restore source order in one transaction."""
    prior = _prior_message_orders(cur, conv)
    written: dict[datetime, list[tuple[MappedMessage, int]]] = defaultdict(list)
    for msg in conv.messages:
        tied = msg.created_at in prior
        cur.execute(
            "INSERT INTO conversation_messages (id, conversation_id, role, "
            "content, created_at) VALUES (%s, %s, %s, %s, %s) "
            "ON CONFLICT (id) DO UPDATE SET role = EXCLUDED.role, "
            "content = EXCLUDED.content, created_at = EXCLUDED.created_at, "
            "conversation_id = EXCLUDED.conversation_id"
            + (" RETURNING write_order" if tied else ""),
            (msg.id, msg.conversation_id, msg.role, msg.content, msg.created_at),
        )
        if tied:
            row = cur.fetchone()
            if row is None:
                raise RuntimeError("Cannot reconcile incomplete imported message ordering")
            written[msg.created_at].append((msg, row[0]))

    ids = _retired_row_ids(conv)
    retired = set(ids)
    moves = []
    for timestamp, group in written.items():
        try:
            moves.extend(_misordered_messages(group, prior[timestamp], retired))
        except RuntimeError as exc:
            raise RuntimeError(f"Conversation {conv.id} at {timestamp.isoformat()}: {exc}") from exc
    ids.extend(msg.id for msg, _ in moves)
    if not ids:
        return
    cur.execute(
        "DELETE FROM conversation_messages "
        "WHERE conversation_id = %s AND id = ANY(%s::uuid[])",
        (conv.id, ids),
    )
    # write_order is GENERATED ALWAYS. Reinsert only displaced imported
    # messages, preserving their UUIDs and timestamps.
    for msg, order in moves:
        cur.execute(
            "INSERT INTO conversation_messages "
            "(id, conversation_id, role, content, created_at, write_order) "
            "OVERRIDING SYSTEM VALUE VALUES (%s, %s, %s, %s, %s, %s)",
            (msg.id, conv.id, msg.role, msg.content, msg.created_at, order),
        )


def _json(value: object) -> object:
    """psycopg2's JSONB adapter, imported lazily so a dry run needs no driver."""
    from psycopg2.extras import Json

    return Json(value)


def _populate(
    db_url: str,
    owner_id: str,
    mapped: MappedAgent,
    *,
    embeddings: EmbeddingSettings | None = None,
    warnings: list[str] | None = None,
) -> dict[str, int]:
    """Write memory docs, conversations, jobs, and settings in one transaction."""
    import psycopg2

    conn = psycopg2.connect(db_url)
    try:
        conn.autocommit = False
        cur = conn.cursor()

        dirty = _write_memory_docs(cur, owner_id, mapped.memory_docs)

        for conv in mapped.conversations:
            cur.execute(
                "INSERT INTO conversations (id, channel, user_id, thread_id, "
                "started_at, last_activity, metadata) "
                "VALUES (%s, %s, %s, %s, %s, %s, %s) "
                "ON CONFLICT (id) DO UPDATE SET channel = EXCLUDED.channel, "
                "user_id = EXCLUDED.user_id, thread_id = EXCLUDED.thread_id, "
                "started_at = EXCLUDED.started_at, last_activity = EXCLUDED.last_activity, "
                "metadata = EXCLUDED.metadata",
                (
                    conv.id,
                    conv.channel,
                    owner_id,
                    conv.thread_id,
                    conv.started_at,
                    conv.last_activity,
                    _json(conv.metadata),
                ),
            )
            _write_messages(cur, conv)

        for setting in mapped.settings:
            cur.execute(
                "INSERT INTO settings (user_id, key, value) VALUES (%s, %s, %s) "
                "ON CONFLICT (user_id, key) DO UPDATE SET value = EXCLUDED.value, "
                "updated_at = NOW()",
                (owner_id, setting.key, _json(setting.value)),
            )

        _write_jobs(cur, owner_id, mapped.jobs)
        chunk_counts = _write_chunks(
            cur, owner_id, mapped.memory_docs, dirty, embeddings, warnings
        )

        conn.commit()
    except Exception:
        conn.rollback()
        raise
    finally:
        conn.close()

    return {
        "memory_docs": len(mapped.memory_docs),
        "conversations": len(mapped.conversations),
        "messages": mapped.message_count,
        "settings": len(mapped.settings),
        "jobs": len(mapped.jobs),
        "job_events": mapped.job_event_count,
        **chunk_counts,
    }


def _write_memory_docs(cur, owner_id: str, docs: list[MappedMemoryDoc]) -> list[str]:
    """Upsert every document; return the paths whose projection is now stale."""
    dirty: list[str] = []
    for doc in docs:
        # V21's UNIQUE NULLS NOT DISTINCT constraint covers agent_id=NULL,
        # so the conflict-tolerant INSERT below safely distinguishes an
        # unchanged row (UPDATE matched nothing) from a new row.
        metadata = {**doc.metadata, "kawarimi_index_version": 1}
        # WI#1251: memory_chunks is the search projection of
        # memory_documents and indexed_at (V27) is its outbox marker.
        # Changed rows clear the marker and retire chunks together. A
        # fully identical, versioned, indexed row keeps its current
        # projection instead of re-entering the bounded repair queue.
        # Unversioned rows deliberately invalidate once even when their
        # content matches: that includes rows stamped by the pre-fix
        # importer. indexed_at IS NULL keeps already-stale rows eligible
        # for chunk retirement too.
        cur.execute(
            "UPDATE memory_documents SET content = %s, metadata = %s, "
            "updated_at = NOW(), indexed_at = NULL "
            "WHERE user_id = %s AND agent_id IS NULL AND path = %s "
            "AND (indexed_at IS NULL "
            "OR (content <> '' AND NOT EXISTS (SELECT 1 FROM memory_chunks "
            "WHERE document_id = memory_documents.id)) "
            "OR content IS DISTINCT FROM %s OR metadata IS DISTINCT FROM %s)",
            (
                doc.content,
                _json(metadata),
                owner_id,
                doc.path,
                doc.content,
                _json(metadata),
            ),
        )
        if cur.rowcount == 0:
            cur.execute(
                "INSERT INTO memory_documents (user_id, agent_id, path, content, metadata) "
                "VALUES (%s, NULL, %s, %s, %s) "
                "ON CONFLICT (user_id, agent_id, path) DO NOTHING",
                (owner_id, doc.path, doc.content, _json(metadata)),
            )
            # A brand-new row owns no chunks; the INSERT above cannot tell us
            # whether it landed, so a re-import of an unchanged row would
            # re-chunk it once. Cheap next to embedding it, and the marker
            # keeps the runtime's repair sweep from doing it a second time.
            if cur.rowcount:
                dirty.append(doc.path)
        else:
            # Idempotent: a document with no chunks (never indexed, or
            # already retired) deletes nothing.
            cur.execute(
                "DELETE FROM memory_chunks WHERE document_id IN ("
                "SELECT id FROM memory_documents "
                "WHERE user_id = %s AND agent_id IS NULL AND path = %s)",
                (owner_id, doc.path),
            )
            dirty.append(doc.path)
    return dirty


def _write_chunks(
    cur,
    owner_id: str,
    docs: list[MappedMemoryDoc],
    dirty: list[str],
    embeddings: EmbeddingSettings | None,
    warnings: list[str] | None,
) -> dict[str, int]:
    """Rebuild the chunk projection (and embeddings) for invalidated documents.

    Only rows this run actually changed are re-chunked: re-embedding every
    unchanged document on a repeat import would cost an embedding call per
    chunk for nothing. Unchanged rows keep the projection they already have.
    """
    if not dirty:
        return {"chunks": 0, "embedded_chunks": 0}

    wanted = [doc for doc in docs if doc.path in set(dirty)]
    counts = {"chunks": 0, "embedded_chunks": 0}
    for doc in wanted:
        if not is_search_indexable_path(doc.path):
            continue
        texts = chunk_document(doc.content)
        if not texts:
            continue
        vectors = _embed_chunks(embeddings, texts, warnings)
        for index, text in enumerate(texts):
            vector = vectors[index] if vectors else None
            cur.execute(
                "INSERT INTO memory_chunks (document_id, chunk_index, content, embedding) "
                "SELECT id, %s, %s, %s::vector FROM memory_documents "
                "WHERE user_id = %s AND agent_id IS NULL AND path = %s "
                "ON CONFLICT (document_id, chunk_index) DO NOTHING",
                (
                    index,
                    text,
                    _vector_literal(vector) if vector else None,
                    owner_id,
                    doc.path,
                ),
            )
            counts["chunks"] += 1
            if vector:
                counts["embedded_chunks"] += 1
        # Same transaction as the chunks, mirroring replace_chunks: the
        # projection is current, so the runtime repair sweep must not re-chunk.
        cur.execute(
            "UPDATE memory_documents SET indexed_at = NOW() "
            "WHERE user_id = %s AND agent_id IS NULL AND path = %s",
            (owner_id, doc.path),
        )
    return counts


def _embed_chunks(
    settings: EmbeddingSettings | None, texts: list[str], warnings: list[str] | None
) -> list[list[float]] | None:
    """Vectors for *texts*, or ``None`` to leave them for the runtime backfill."""
    if settings is None or not settings.usable:
        return None
    try:
        return embed_batch(settings, texts)
    except EmbeddingError as exc:
        if warnings is not None:
            warnings.append(f"chunks left unembedded: {exc}")
        return None


def _vector_literal(vector: list[float]) -> str:
    """pgvector text form; psycopg2 has no native adapter for a float list."""
    return "[" + ",".join(repr(value) for value in vector) + "]"


def _write_jobs(cur, owner_id: str, jobs: list[MappedJob]) -> None:
    """Upsert every imported job and re-import its event trail."""
    for job in jobs:
        cur.execute(
            "INSERT INTO agent_jobs (id, title, description, category, status, source, "
            "user_id, job_mode, estimated_time_secs, repair_attempts, success, "
            "failure_reason, created_at, started_at, completed_at) "
            "VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s) "
            "ON CONFLICT (id) DO UPDATE SET title = EXCLUDED.title, "
            "description = EXCLUDED.description, category = EXCLUDED.category, "
            "status = EXCLUDED.status, user_id = EXCLUDED.user_id, "
            "estimated_time_secs = EXCLUDED.estimated_time_secs, "
            "repair_attempts = EXCLUDED.repair_attempts, success = EXCLUDED.success, "
            "failure_reason = EXCLUDED.failure_reason, created_at = EXCLUDED.created_at, "
            "started_at = EXCLUDED.started_at, completed_at = EXCLUDED.completed_at",
            (
                job.id,
                job.title,
                job.description,
                job.category,
                job.status,
                job.source,
                owner_id,
                job.job_mode,
                job.estimated_time_secs,
                job.repair_attempts,
                job.success,
                job.failure_reason,
                job.created_at,
                job.started_at,
                job.completed_at,
            ),
        )
        # The event trail is a projection of the source board, so a re-import
        # replaces it wholesale rather than appending a second copy.
        cur.execute("DELETE FROM job_events WHERE job_id = %s", (job.id,))
        for event in job.events:
            cur.execute(
                "INSERT INTO job_events (job_id, event_type, data, created_at) "
                "VALUES (%s, %s, %s, COALESCE(%s, NOW()))",
                (job.id, event.event_type, _json(event.data), event.created_at),
            )


def _insert_secrets(
    db_url: str,
    master_key: str,
    owner_id: str,
    mapped: MappedAgent,
    result: ImportResult,
) -> None:
    """Encrypt each secret into the secrets table (reuses secrets_ops crypto).

    secrets_ops.insert_secret is an upsert (ON CONFLICT (user_id, name)
    DO UPDATE), so re-imports update rather than duplicate.
    """
    inserted = 0
    for secret in mapped.secrets:
        try:
            secrets_ops.insert_secret(
                db_url, master_key, owner_id, secret.name, secret.value
            )
            inserted += 1
        except Exception as exc:
            result.warnings.append(f"secret '{secret.name}' not stored: {exc}")
    result.counts["secrets"] = inserted
