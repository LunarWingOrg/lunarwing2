"""Read a Hermes kanban board (``kanban.db``) into source IR.

Hermes keeps its multi-agent task board in ``<home>/kanban.db``: ``tasks`` is the
card table, and ``task_runs`` / ``task_comments`` / ``task_events`` /
``task_links`` / ``task_attachments`` / ``kanban_notify_subs`` hang off it.
LunarWing has no board, but ``agent_jobs`` is its durable record of a unit of
agent work, so a card becomes a job and everything hanging off the card becomes
``job_events`` rows (see ``mapper._map_jobs``).

Read-only and schema-drift tolerant: every table is read with ``SELECT *`` and
only the columns this adapter models are promoted, so an older or newer Hermes
board still imports what it has. The file is opened through a percent-encoded
``mode=ro`` URI, so a path containing ``?`` or ``#`` cannot redirect the open.
"""

from __future__ import annotations

import sqlite3
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import quote

# Guard rails: a board is migration input, not a reason to exhaust memory.
MAX_KANBAN_TASKS = 100_000
MAX_PER_TASK_ROWS = 1_000

# Columns with a home on HermesKanbanTask; everything else scalar lands in
# ``extra`` so a newer board loses nothing.
_PROMOTED_TASK_COLUMNS = frozenset(
    {
        "id", "title", "body", "status", "assignee", "priority", "created_by",
        "created_at", "started_at", "completed_at", "workspace_kind",
        "workspace_path", "branch_name", "project_id", "tenant", "result",
        "idempotency_key", "consecutive_failures", "last_failure_error",
        "max_runtime_seconds", "current_run_id", "workflow_template_id",
        "current_step_key", "skills", "model_override", "max_retries",
        "goal_mode", "goal_max_turns", "session_id", "block_kind",
        "block_recurrences", "claim_lock", "claim_expires", "worker_pid",
        "last_heartbeat_at",
    }
)

# (table, ORDER BY clause) for every child table keyed by ``task_id``.
_CHILD_TABLES = (
    ("task_comments", "created_at, id"),
    ("task_runs", "started_at, id"),
    ("task_events", "id"),
    ("task_attachments", "created_at, id"),
    ("kanban_notify_subs", "created_at"),
)


@dataclass
class HermesKanbanTask:
    """One Hermes kanban card plus everything hanging off it."""

    id: str
    title: str
    body: str = ""
    status: str = "todo"
    assignee: str | None = None
    priority: int = 0
    created_by: str | None = None
    created_at: float = 0.0
    started_at: float | None = None
    completed_at: float | None = None
    workspace_kind: str = ""
    workspace_path: str | None = None
    branch_name: str | None = None
    project_id: str | None = None
    tenant: str | None = None
    result: str | None = None
    idempotency_key: str | None = None
    consecutive_failures: int = 0
    last_failure_error: str | None = None
    max_runtime_seconds: int | None = None
    current_run_id: int | None = None
    workflow_template_id: str | None = None
    current_step_key: str | None = None
    skills: str | None = None
    model_override: str | None = None
    max_retries: int | None = None
    goal_mode: bool = False
    goal_max_turns: int | None = None
    session_id: str | None = None
    block_kind: str | None = None
    block_recurrences: int = 0
    claim_lock: str | None = None
    claim_expires: float | None = None
    worker_pid: int | None = None
    last_heartbeat_at: float | None = None
    # Unmodelled scalar columns, verbatim.
    extra: dict[str, object] = field(default_factory=dict)
    # Child rows as plain dicts (column -> value), oldest first.
    comments: list[dict[str, object]] = field(default_factory=list)
    runs: list[dict[str, object]] = field(default_factory=list)
    events: list[dict[str, object]] = field(default_factory=list)
    attachments: list[dict[str, object]] = field(default_factory=list)
    notify_subs: list[dict[str, object]] = field(default_factory=list)
    parents: list[str] = field(default_factory=list)
    children: list[str] = field(default_factory=list)

    @property
    def child_row_count(self) -> int:
        return (
            len(self.comments)
            + len(self.runs)
            + len(self.events)
            + len(self.attachments)
            + len(self.notify_subs)
        )


@dataclass
class HermesKanbanBoard:
    """What one ``kanban.db`` contributed, plus whatever went wrong reading it."""

    source_path: str
    tasks: list[HermesKanbanTask] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)

    @property
    def count(self) -> int:
        return len(self.tasks)


def read_kanban(home: Path) -> HermesKanbanBoard | None:
    """Read ``<home>/kanban.db``, or ``None`` when the agent has no board."""
    db = home / "kanban.db"
    if not db.is_file():
        return None

    board = HermesKanbanBoard(source_path=str(db))
    try:
        conn = sqlite3.connect(_readonly_uri(db), uri=True)
    except sqlite3.Error as exc:
        board.warnings.append(f"could not open kanban.db read-only: {exc}")
        return board

    conn.row_factory = sqlite3.Row
    try:
        _read_tasks(conn, board)
    finally:
        conn.close()
    return board


def _readonly_uri(db: Path) -> str:
    """A read-only SQLite URI whose path is percent-encoded.

    An unencoded ``?`` or ``#`` would be read as the start of the URI query or
    fragment, so the file opened would not be the one requested.
    """
    return f"file:{quote(str(db.resolve()))}?mode=ro"


def _read_tasks(conn: sqlite3.Connection, board: HermesKanbanBoard) -> None:
    try:
        rows = conn.execute(
            "SELECT * FROM tasks ORDER BY created_at, id LIMIT ?", (MAX_KANBAN_TASKS + 1,)
        )
        for index, row in enumerate(rows):
            if index == MAX_KANBAN_TASKS:
                board.warnings.append(f"tasks truncated (> {MAX_KANBAN_TASKS})")
                break
            task = _task(dict(row))
            _read_children(conn, task, board)
            board.tasks.append(task)
    except sqlite3.Error as exc:
        board.warnings.append(f"kanban.db has no readable tasks table: {exc}")


def _read_children(
    conn: sqlite3.Connection, task: HermesKanbanTask, board: HermesKanbanBoard
) -> None:
    """Attach every child table this board actually has.

    A missing child table is a warning, never a failure: older boards carry
    fewer tables, and a board with no comments is not a broken board.
    """
    for table, order in _CHILD_TABLES:
        rows = _child_rows(conn, table, order, task.id, board)
        if table == "task_comments":
            task.comments = rows
        elif table == "task_runs":
            task.runs = rows
        elif table == "task_events":
            task.events = rows
        elif table == "task_attachments":
            task.attachments = rows
        else:
            task.notify_subs = rows

    task.parents = _link_ids(conn, "parent_id", "child_id", task.id, board)
    task.children = _link_ids(conn, "child_id", "parent_id", task.id, board)


def _child_rows(
    conn: sqlite3.Connection,
    table: str,
    order: str,
    task_id: str,
    board: HermesKanbanBoard,
) -> list[dict[str, object]]:
    # Both identifiers are literals from _CHILD_TABLES, never source input.
    sql = f'SELECT * FROM "{table}" WHERE task_id = ? ORDER BY {order} LIMIT ?'
    try:
        rows = conn.execute(sql, (task_id, MAX_PER_TASK_ROWS + 1)).fetchall()
    except sqlite3.Error as exc:
        board.warnings.append(f"task {task_id}: no readable {table}: {exc}")
        return []

    if len(rows) > MAX_PER_TASK_ROWS:
        board.warnings.append(
            f"task {task_id}: {table} truncated (> {MAX_PER_TASK_ROWS})"
        )
        rows = rows[:MAX_PER_TASK_ROWS]
    return [dict(row) for row in rows]


def _link_ids(
    conn: sqlite3.Connection,
    select: str,
    where: str,
    task_id: str,
    board: HermesKanbanBoard,
) -> list[str]:
    """Ids on the other side of ``task_links`` for this card."""
    # Column names are literals chosen by the caller, never source input.
    sql = f'SELECT "{select}" FROM task_links WHERE "{where}" = ? ORDER BY "{select}" LIMIT ?'
    try:
        rows = conn.execute(sql, (task_id, MAX_PER_TASK_ROWS + 1)).fetchall()
    except sqlite3.Error as exc:
        board.warnings.append(f"task {task_id}: no readable task_links: {exc}")
        return []
    if len(rows) > MAX_PER_TASK_ROWS:
        board.warnings.append(
            f"task {task_id}: task_links {select} truncated (> {MAX_PER_TASK_ROWS})"
        )
    return [str(row[0]) for row in rows[:MAX_PER_TASK_ROWS]]


def _task(data: dict[str, object]) -> HermesKanbanTask:
    """Build one card, promoting modelled columns and keeping the rest."""
    return HermesKanbanTask(
        id=str(data.get("id") or ""),
        title=str(data.get("title") or ""),
        body=str(data.get("body") or ""),
        # Keep an absent or empty status empty: the mapper treats it as
        # unknown and imports the card as inert history, never as `todo`
        # (which would make it a live pending job, WI#1326).
        status=str(data.get("status") or ""),
        assignee=_opt_str(data.get("assignee")),
        priority=_as_int(data.get("priority")),
        created_by=_opt_str(data.get("created_by")),
        created_at=_as_float(data.get("created_at")),
        started_at=_opt_float(data.get("started_at")),
        completed_at=_opt_float(data.get("completed_at")),
        workspace_kind=str(data.get("workspace_kind") or ""),
        workspace_path=_opt_str(data.get("workspace_path")),
        branch_name=_opt_str(data.get("branch_name")),
        project_id=_opt_str(data.get("project_id")),
        tenant=_opt_str(data.get("tenant")),
        result=_opt_str(data.get("result")),
        idempotency_key=_opt_str(data.get("idempotency_key")),
        consecutive_failures=_as_int(data.get("consecutive_failures")),
        last_failure_error=_opt_str(data.get("last_failure_error")),
        max_runtime_seconds=_opt_int(data.get("max_runtime_seconds")),
        current_run_id=_opt_int(data.get("current_run_id")),
        workflow_template_id=_opt_str(data.get("workflow_template_id")),
        current_step_key=_opt_str(data.get("current_step_key")),
        skills=_opt_str(data.get("skills")),
        model_override=_opt_str(data.get("model_override")),
        max_retries=_opt_int(data.get("max_retries")),
        goal_mode=_as_bool(data.get("goal_mode")),
        goal_max_turns=_opt_int(data.get("goal_max_turns")),
        session_id=_opt_str(data.get("session_id")),
        block_kind=_opt_str(data.get("block_kind")),
        block_recurrences=_as_int(data.get("block_recurrences")),
        claim_lock=_opt_str(data.get("claim_lock")),
        claim_expires=_opt_float(data.get("claim_expires")),
        worker_pid=_opt_int(data.get("worker_pid")),
        last_heartbeat_at=_opt_float(data.get("last_heartbeat_at")),
        extra={
            key: value
            for key, value in data.items()
            if key not in _PROMOTED_TASK_COLUMNS and _is_scalar(value)
        },
    )


def _is_scalar(value: object) -> bool:
    return isinstance(value, (str, int, float, bool)) or value is None


def _opt_str(value: object) -> str | None:
    if value is None:
        return None
    text = str(value)
    return text if text != "" else None


def _as_int(value: object) -> int:
    try:
        return int(value)  # type: ignore[arg-type]
    except (TypeError, ValueError):
        return 0


def _opt_int(value: object) -> int | None:
    try:
        return int(value)  # type: ignore[arg-type]
    except (TypeError, ValueError):
        return None


def _as_float(value: object) -> float:
    try:
        return float(value)  # type: ignore[arg-type]
    except (TypeError, ValueError):
        return 0.0


def _opt_float(value: object) -> float | None:
    try:
        return float(value)  # type: ignore[arg-type]
    except (TypeError, ValueError):
        return None


def _as_bool(value: object) -> bool:
    return bool(value or 0)
