"""Pure transform: ``HermesAgentSnapshot`` -> ``MappedAgent`` (LunarWing rows).

No I/O, no DB, no owner id. Deterministic: identical input yields identical
output (``uuid5`` ids, sorted iteration), so a re-import updates rather than
duplicates. ``user_id`` (owner scope) is bound later by ``loader.py``.
"""

from __future__ import annotations

import hashlib
import json
import re
import uuid
from datetime import datetime, timezone

from hermes_kawarimi.kanban import HermesKanbanTask
from hermes_kawarimi.model import (
    HermesAgentSnapshot,
    MappedAgent,
    MappedConversation,
    MappedJob,
    MappedJobEvent,
    MappedMemoryDoc,
    MappedMessage,
    MappedSecret,
    MappedSetting,
)
from hermes_kawarimi.skills_mapper import map_skills
from hermes_kawarimi.tool_transcript import fold_session_messages

# Fixed namespace so conversation/message UUIDs are stable across runs.
NAMESPACE = uuid.uuid5(uuid.NAMESPACE_URL, "https://lunarwing/hermes_kawarimi")

# Matches secrets_ops.validate_secret_name — names outside this are skipped.
_SECRET_NAME_RE = re.compile(r"^[a-zA-Z0-9_/-]+$")

# Env keys carrying credentials -> a friendly provider tag.
_PROVIDER_MAP = {
    "ANTHROPIC_API_KEY": "anthropic",
    "OPENAI_API_KEY": "openai",
    "OPENROUTER_API_KEY": "openrouter",
    "GROQ_API_KEY": "groq",
    "GEMINI_API_KEY": "google",
    "GOOGLE_API_KEY": "google",
    "MISTRAL_API_KEY": "mistral",
    "DEEPSEEK_API_KEY": "deepseek",
    "XAI_API_KEY": "xai",
    "TOGETHER_API_KEY": "together",
    "FIREWORKS_API_KEY": "fireworks",
    "COHERE_API_KEY": "cohere",
    "HF_TOKEN": "huggingface",
    "HUGGINGFACE_API_KEY": "huggingface",
}

# Substrings that mark an env key as a secret rather than plain config.
_SECRET_HINTS = (
    "API_KEY",
    "APIKEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "PRIVATE_KEY",
    "ACCESS_KEY",
    "BEARER",
)


def map_agent(snap: HermesAgentSnapshot) -> MappedAgent:
    out = MappedAgent(warnings=list(snap.warnings), leftovers=snap.leftovers)
    _map_memory(snap, out)
    _map_provider_memory(snap, out)
    _map_conversations(snap, out)
    _map_jobs(snap, out)
    _map_secrets(snap, out)
    _map_settings(snap, out)
    _map_skills(snap, out)
    return out


# --------------------------------------------------------------------------- #
# memory_documents
# --------------------------------------------------------------------------- #


def _map_memory(snap: HermesAgentSnapshot, out: MappedAgent) -> None:
    for path in sorted(snap.markdown_docs):
        out.memory_docs.append(
            MappedMemoryDoc(
                path=path,
                content=snap.markdown_docs[path],
                metadata={"imported_from": "hermes"},
            )
        )
    # Non-destructive reference copy of the full config so nothing is lost when
    # only a curated subset is promoted to settings.
    if snap.config:
        out.memory_docs.append(
            MappedMemoryDoc(
                path="imported/hermes-config.json",
                content=json.dumps(
                    snap.config, indent=2, sort_keys=True, default=str
                ),
                metadata={"imported_from": "hermes", "kind": "config"},
            )
        )


# --------------------------------------------------------------------------- #
# memory providers (Mem0 / Enfold)
# --------------------------------------------------------------------------- #

# Facts land as one memory document each, under a per-provider prefix. The path
# is derived from the source id so a re-import updates the same row instead of
# appending a second copy, matching how the rest of the adapter stays idempotent.
PROVIDER_DOC_PREFIX = "imported/hermes-memory"


def _map_provider_memory(snap: HermesAgentSnapshot, out: MappedAgent) -> None:
    """Map every provider fact into its own ``memory_documents`` row.

    One document per fact, not one blob per provider: LunarWing searches and
    chunks per document, so a single concatenated file would bury every fact
    behind one path and lose the per-fact identity the source store has.
    """
    for store in snap.memory_providers:
        out.warnings.extend(f"{store.provider}: {w}" for w in store.warnings)
        # The store's own count, before per-fact dedup: this is what the
        # provider actually holds, and reporting the post-dedup number would
        # hide how many facts the import could not give a unique path.
        out.provider_facts[store.provider] = store.count
        if not store.facts:
            continue

        seen: set[str] = set()
        for fact in store.facts:
            path = f"{PROVIDER_DOC_PREFIX}/{store.provider}/{_fact_slug(fact.source_id)}"
            if path in seen:
                out.warnings.append(
                    f"{store.provider}: fact id {fact.source_id!r} collides with an "
                    f"earlier fact at {path} — only the first copy is imported"
                )
                continue
            seen.add(path)
            out.memory_docs.append(
                MappedMemoryDoc(
                    path=path,
                    content=fact.content,
                    metadata=_clean(
                        {
                            "imported_from": "hermes",
                            "provider": store.provider,
                            "source_id": fact.source_id,
                            "category": fact.category or None,
                            "tags": fact.tags or None,
                            "created_at": fact.created_at or None,
                            "updated_at": fact.updated_at or None,
                            "attributes": fact.attributes or None,
                        }
                    ),
                )
            )


def _fact_slug(source_id: str) -> str:
    """A filesystem-safe, collision-free document name for a source id.

    Two ids that differ only in a character this replaces (``a/b`` vs ``a:b``)
    would otherwise land on one path and one of them would be dropped, so the
    slug is suffixed with a short digest of the *original* id whenever the
    replacement changed anything.
    """
    slug = re.sub(r"[^a-zA-Z0-9._-]+", "-", source_id).strip("-.")
    if slug != source_id:
        digest = hashlib.sha256(source_id.encode("utf-8", "surrogatepass")).hexdigest()[:8]
        slug = f"{slug[:111]}-{digest}" if slug else digest
    return slug[:120] or "fact"


# --------------------------------------------------------------------------- #
# agent_jobs + job_events (Hermes kanban board)
# --------------------------------------------------------------------------- #

# Hermes board status -> LunarWing JobState. LunarWing's own state machine has
# no triage/review/blocked, so those collapse onto the nearest state: Pending
# for a card that has not started, and a terminal state for one that has.
_KANBAN_STATUS = {
    "triage": "pending",
    "todo": "pending",
    "scheduled": "pending",
    "ready": "pending",
    "running": "in_progress",
    "blocked": "stuck",
    "review": "completed",
    "done": "completed",
    "archived": "cancelled",
}

# State for a card whose Hermes status this adapter does not recognise (an
# empty status, a newer board schema, a hand-edited or tampered card). It must
# never fall back to an active state: Pending, InProgress and Stuck are live
# jobs in the daemon, and an unknown card would become a promptable job with
# no scheduler runtime behind it and no way to cancel it (WI#1326). Failed is
# terminal and inert, so the card stays as read-only history and the report
# carries a warning naming it.
_UNKNOWN_KANBAN_STATUS = "failed"

# Statuses that record an outcome for the stored ``success`` column.
_TERMINAL_STATUSES = frozenset({"completed", "failed", "cancelled", "stuck"})


def _map_jobs(snap: HermesAgentSnapshot, out: MappedAgent) -> None:
    """Map every kanban card into an ``agent_jobs`` row plus its events.

    Everything the board hangs off a card (comments, runs, raw events,
    attachments, notify subscriptions, parent/child links) becomes
    ``job_events`` rows: LunarWing has no board, and ``job_events`` is the one
    durable per-job audit trail it does have.
    """
    board = snap.kanban
    if board is None:
        return
    out.warnings.extend(f"kanban: {w}" for w in board.warnings)

    for task in board.tasks:
        if not task.id:
            out.warnings.append("kanban: skipped a task with no id")
            continue
        status = _KANBAN_STATUS.get(task.status)
        if status is None:
            out.warnings.append(
                f"kanban: task {task.id}: unknown status {task.status!r} — "
                f"imported as {_UNKNOWN_KANBAN_STATUS!r} (read-only history)"
            )
            status = _UNKNOWN_KANBAN_STATUS
        out.jobs.append(_map_job(task, status))


def _map_job(task: HermesKanbanTask, status: str) -> MappedJob:
    created = _epoch(task.created_at) or _EPOCH0
    job = MappedJob(
        id=_uuid5(f"kanban-task:{task.id}"),
        title=task.title or f"Hermes task {task.id}",
        description=task.body or "",
        status=status,
        category=task.workspace_kind or None,
        estimated_time_secs=task.max_runtime_seconds,
        repair_attempts=task.consecutive_failures,
        success=_success_for(status),
        failure_reason=task.last_failure_error,
        created_at=created,
        started_at=_epoch(task.started_at),
        completed_at=_epoch(task.completed_at),
    )
    job.events = _map_job_events(task, created)
    return job


def _success_for(status: str) -> bool | None:
    """Only a finished card has a known outcome; an open one is undecided."""
    if status not in _TERMINAL_STATUSES:
        return None
    return status == "completed"


def _map_job_events(task: HermesKanbanTask, created: datetime) -> list[MappedJobEvent]:
    """The card's own fields as one event, then one event per child row."""
    events = [
        MappedJobEvent(
            id=0,
            event_type="hermes_task",
            data=_clean(_task_event_fields(task)),
            created_at=created,
        )
    ]
    events.extend(_child_events(task))
    return events


def _task_event_fields(task: HermesKanbanTask) -> dict[str, object]:
    """Every modelled card field, with empties dropped so the row stays small."""
    return {
        "task_id": task.id,
        "hermes_status": task.status,
        "assignee": task.assignee,
        "priority": task.priority or None,
        "created_by": task.created_by,
        "workspace_kind": task.workspace_kind or None,
        "workspace_path": task.workspace_path,
        "branch_name": task.branch_name,
        "project_id": task.project_id,
        "tenant": task.tenant,
        "result": task.result,
        "idempotency_key": task.idempotency_key,
        "max_runtime_seconds": task.max_runtime_seconds,
        "current_run_id": task.current_run_id,
        "workflow_template_id": task.workflow_template_id,
        "current_step_key": task.current_step_key,
        "skills": task.skills,
        "model_override": task.model_override,
        "max_retries": task.max_retries,
        "goal_mode": task.goal_mode or None,
        "goal_max_turns": task.goal_max_turns,
        "session_id": task.session_id,
        "block_kind": task.block_kind,
        "block_recurrences": task.block_recurrences or None,
        "claim_lock": task.claim_lock,
        "worker_pid": task.worker_pid,
        "last_heartbeat_at": task.last_heartbeat_at,
        "extra": task.extra or None,
    }


def _child_events(task: HermesKanbanTask) -> list[MappedJobEvent]:
    """One event per child row, grouped by the table it came from."""
    events: list[MappedJobEvent] = []
    groups = (
        ("hermes_comment", task.comments),
        ("hermes_run", task.runs),
        ("hermes_event", task.events),
        ("hermes_attachment", task.attachments),
        ("hermes_notify_sub", task.notify_subs),
    )
    for event_type, rows in groups:
        for row in rows:
            events.append(
                MappedJobEvent(
                    id=_as_int(row.get("id")),
                    event_type=event_type,
                    data={k: v for k, v in row.items() if _is_scalar(v)},
                    created_at=_epoch(_as_float(row.get("created_at") or row.get("started_at"))),
                )
            )
    for parent in task.parents:
        events.append(
            MappedJobEvent(
                id=0, event_type="hermes_link_parent", data={"task_id": parent}, created_at=None
            )
        )
    for child in task.children:
        events.append(
            MappedJobEvent(
                id=0, event_type="hermes_link_child", data={"task_id": child}, created_at=None
            )
        )
    return events


# --------------------------------------------------------------------------- #
# conversations + conversation_messages
# --------------------------------------------------------------------------- #


def _map_conversations(snap: HermesAgentSnapshot, out: MappedAgent) -> None:
    for session in snap.sessions:
        conv_id = _uuid5(f"session:{session.id}")

        msg_times = [m.timestamp for m in session.messages if m.timestamp > 0]
        started = _epoch(session.started_at) or (
            _epoch(min(msg_times)) if msg_times else _EPOCH0
        )
        last = _epoch(session.ended_at or 0) or (
            _epoch(max(msg_times)) if msg_times else started
        )

        metadata = _clean(
            {
                "imported_from": "hermes",
                "hermes_session_id": session.id,
                "source": session.source,
                "title": session.title,
                "model": session.model,
                "profile_name": session.profile_name,
                "archived": session.archived or None,
            }
        )

        conv = MappedConversation(
            id=conv_id,
            channel=session.source or "hermes",
            thread_id=session.thread_id or session.chat_id,
            started_at=started,
            last_activity=last,
            metadata=metadata,
        )

        # WI#1263: a turn that called tools is folded into LunarWing's own
        # durable shape — one `tool_calls` row plus the final answer — instead
        # of being copied row-for-row, which dropped the call or surfaced the
        # raw call JSON as a second assistant reply.
        emitted, retired, fold_warnings = fold_session_messages(
            session.messages, session.id
        )
        out.warnings.extend(fold_warnings)
        conv.retired_message_ids = retired

        for row in emitted:
            conv.messages.append(
                MappedMessage(
                    id=message_row_id(session.id, row.source_id),
                    conversation_id=conv_id,
                    role=row.role,
                    content=row.content,
                    created_at=_epoch(row.timestamp) or started,
                )
            )
        out.conversations.append(conv)


# --------------------------------------------------------------------------- #
# secrets
# --------------------------------------------------------------------------- #


def _map_secrets(snap: HermesAgentSnapshot, out: MappedAgent) -> None:
    seen: set[str] = set()
    for key in sorted(snap.env):
        value = snap.env[key]
        if not value or not _is_secret_key(key):
            continue
        name = key.lower()
        if not _SECRET_NAME_RE.match(name):
            out.warnings.append(f"skipped secret with unsupported name: {key}")
            continue
        if name in seen:
            continue
        seen.add(name)
        out.secrets.append(
            MappedSecret(name=name, value=value, provider=_provider_for(key))
        )

    # auth.json (oauth grants) is nested and schema-variable; carry it whole,
    # encrypted, so nothing is lost and no fragile per-field parsing is needed.
    if snap.auth:
        name = "hermes_auth_json"
        if name not in seen:
            out.secrets.append(
                MappedSecret(
                    name=name,
                    value=json.dumps(snap.auth, sort_keys=True),
                    provider="hermes",
                )
            )


def _is_secret_key(key: str) -> bool:
    up = key.upper()
    if up in _PROVIDER_MAP:
        return True
    return any(hint in up for hint in _SECRET_HINTS)


def _provider_for(key: str) -> str | None:
    up = key.upper()
    if up in _PROVIDER_MAP:
        return _PROVIDER_MAP[up]
    if up.endswith("_API_KEY"):
        prefix = key[: -len("_API_KEY")]
        return prefix.lower() or None
    return None


# --------------------------------------------------------------------------- #
# skills (Phase 2 — flat-layout LunarWing skills)
# --------------------------------------------------------------------------- #


def _map_skills(snap: HermesAgentSnapshot, out: MappedAgent) -> None:
    """Map Hermes ``skills/`` into ``MappedSkill`` rows (flattened)."""
    if not snap.skills:
        return
    mapped, warnings = map_skills(snap.skills)
    out.skills.extend(mapped)
    out.warnings.extend(warnings)
    # Per-skill translation notes also ride on the row for the preview, but the
    # import result only carries agent-level warnings — so lift them here or a
    # lossy translation would reach an operator only in the dry run.
    for skill in mapped:
        out.warnings.extend(f"skill {skill.source_rel}: {w}" for w in skill.warnings)


# --------------------------------------------------------------------------- #
# settings (curated, namespaced to avoid colliding with LunarWing's own keys)
# --------------------------------------------------------------------------- #


def _map_settings(snap: HermesAgentSnapshot, out: MappedAgent) -> None:
    for key in sorted(snap.config):
        value = snap.config[key]
        # Only promote top-level scalars; nested structures stay in the
        # reference config doc. Namespaced under "hermes." so we never clobber
        # LunarWing's own settings keys (e.g. "agent.name", "sandbox.enabled").
        if isinstance(value, (str, int, float, bool)):
            out.settings.append(MappedSetting(key=f"hermes.{key}", value=value))


# --------------------------------------------------------------------------- #
# helpers
# --------------------------------------------------------------------------- #

_EPOCH0 = datetime(1970, 1, 1, tzinfo=timezone.utc)


def _uuid5(name: str) -> str:
    return str(uuid.uuid5(NAMESPACE, name))


def message_row_id(session_id: str, source_message_id: int) -> str:
    """Durable row id for one source message — the re-import update key.

    Public because the loader retires rows the transcript fold consumed
    (WI#1263) and must derive the same id.
    """
    return _uuid5(f"message:{session_id}:{source_message_id}")


def _epoch(ts: float | None) -> datetime | None:
    """Epoch seconds -> aware UTC datetime, or None for missing/invalid."""
    if not ts or ts <= 0:
        return None
    try:
        return datetime.fromtimestamp(ts, tz=timezone.utc)
    except (OverflowError, OSError, ValueError):
        return None


def _clean(d: dict[str, object]) -> dict[str, object]:
    return {k: v for k, v in d.items() if v is not None}


def _is_scalar(value: object) -> bool:
    return isinstance(value, (str, int, float, bool)) or value is None


def _as_int(value: object) -> int:
    try:
        return int(value)  # type: ignore[arg-type]
    except (TypeError, ValueError):
        return 0


def _as_float(value: object) -> float:
    try:
        return float(value)  # type: ignore[arg-type]
    except (TypeError, ValueError):
        return 0.0
