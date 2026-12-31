"""Tests for the kanban board reader and its mapping onto ``agent_jobs``.

Two properties carry the weight: the reader must never write to the source
board (it is migration input, and ``--apply`` runs as root), and nothing the
board holds may be dropped on the way to ``agent_jobs`` / ``job_events``.
"""

from __future__ import annotations

import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from hermes_kawarimi.kanban import (
    MAX_PER_TASK_ROWS,
    HermesKanbanBoard,
    read_kanban,
)
from hermes_kawarimi.mapper import _map_jobs, map_agent
from hermes_kawarimi.model import HermesAgentSnapshot, MappedAgent

TASK_COLUMNS = """
    id TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT, assignee TEXT,
    status TEXT NOT NULL, priority INTEGER DEFAULT 0, created_by TEXT,
    created_at INTEGER NOT NULL, started_at INTEGER, completed_at INTEGER,
    workspace_kind TEXT NOT NULL DEFAULT 'scratch', workspace_path TEXT,
    branch_name TEXT, project_id TEXT, claim_lock TEXT, claim_expires INTEGER,
    tenant TEXT, result TEXT, idempotency_key TEXT,
    consecutive_failures INTEGER NOT NULL DEFAULT 0, worker_pid INTEGER,
    last_failure_error TEXT, max_runtime_seconds INTEGER,
    last_heartbeat_at INTEGER, current_run_id INTEGER, workflow_template_id TEXT,
    current_step_key TEXT, skills TEXT, model_override TEXT, max_retries INTEGER,
    goal_mode INTEGER NOT NULL DEFAULT 0, goal_max_turns INTEGER, session_id TEXT,
    block_kind TEXT, block_recurrences INTEGER NOT NULL DEFAULT 0, future_col TEXT
"""

CHILD_SCHEMA = """
CREATE TABLE task_comments (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL,
    author TEXT NOT NULL, body TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE task_runs (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL,
    profile TEXT, step_key TEXT, status TEXT NOT NULL, started_at INTEGER NOT NULL,
    ended_at INTEGER, outcome TEXT, summary TEXT, metadata TEXT, error TEXT);
CREATE TABLE task_events (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL,
    run_id INTEGER, kind TEXT NOT NULL, payload TEXT, created_at INTEGER NOT NULL);
CREATE TABLE task_attachments (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL,
    filename TEXT NOT NULL, stored_path TEXT NOT NULL, content_type TEXT,
    size INTEGER NOT NULL DEFAULT 0, uploaded_by TEXT, created_at INTEGER NOT NULL);
CREATE TABLE kanban_notify_subs (task_id TEXT NOT NULL, platform TEXT NOT NULL,
    chat_id TEXT NOT NULL, thread_id TEXT NOT NULL DEFAULT '', user_id TEXT,
    notifier_profile TEXT, created_at INTEGER NOT NULL,
    last_event_id INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (task_id, platform, chat_id, thread_id));
CREATE TABLE task_links (parent_id TEXT NOT NULL, child_id TEXT NOT NULL,
    PRIMARY KEY (parent_id, child_id));
"""


def _board(root: Path, *, tasks: list[tuple], children: bool = True) -> Path:
    root.mkdir(parents=True, exist_ok=True)
    db = root / "kanban.db"
    conn = sqlite3.connect(str(db))
    conn.execute(f"CREATE TABLE tasks ({TASK_COLUMNS})")
    if children:
        conn.executescript(CHILD_SCHEMA)
    conn.executemany(
        "INSERT INTO tasks (id, title, body, status, created_at) VALUES (?, ?, ?, ?, ?)",
        tasks,
    )
    conn.commit()
    conn.close()
    return db


class ReaderTest(unittest.TestCase):
    def test_board_and_both_link_directions_are_bounded_and_report_truncation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db = _board(root, tasks=[(f"t{i}", "T", "", "todo", i) for i in range(4)])
            conn = sqlite3.connect(db)
            conn.executemany("INSERT INTO task_links VALUES (?, ?)", [
                ("t0", "t2"), ("t0", "t3"), ("t1", "t0"), ("t3", "t0"),
            ])
            conn.commit()
            conn.close()
            with (
                mock.patch("hermes_kawarimi.kanban.MAX_KANBAN_TASKS", 1),
                mock.patch("hermes_kawarimi.kanban.MAX_PER_TASK_ROWS", 1),
            ):
                board = read_kanban(root)
            self.assertEqual(board.count, 1)
            self.assertEqual(board.tasks[0].children, ["t2"])
            self.assertEqual(board.tasks[0].parents, ["t1"])
            for table in ("tasks", "task_links parent_id", "task_links child_id"):
                self.assertIn(f"{table} truncated", " ".join(board.warnings))

    def test_absent_board_is_none(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            self.assertIsNone(read_kanban(Path(tmp)))

    def test_reads_tasks_without_writing_to_the_source(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db = _board(root, tasks=[("t-1", "Ship it", "body", "done", 1700000000)])
            before = db.read_bytes()

            board = read_kanban(root)

            self.assertIsNotNone(board)
            self.assertEqual(board.count, 1)
            self.assertEqual(board.tasks[0].id, "t-1")
            self.assertEqual(board.tasks[0].body, "body")
            self.assertEqual(db.read_bytes(), before, "the source board must not change")

    def test_unmodelled_columns_are_kept_in_extra(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "todo", 1)])
            conn = sqlite3.connect(str(root / "kanban.db"))
            conn.execute("UPDATE tasks SET future_col = 'keepme'")
            conn.commit()
            conn.close()

            task = read_kanban(root).tasks[0]

            self.assertEqual(task.extra.get("future_col"), "keepme")

    def test_missing_child_tables_are_warnings_not_failures(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "todo", 1)], children=False)

            board = read_kanban(root)

            self.assertEqual(board.count, 1)
            self.assertEqual(board.tasks[0].comments, [])
            self.assertTrue(any("task_comments" in w for w in board.warnings))

    def test_unreadable_tasks_table_is_reported(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            root.mkdir(exist_ok=True)
            conn = sqlite3.connect(str(root / "kanban.db"))
            conn.execute("CREATE TABLE unrelated (x TEXT)")
            conn.commit()
            conn.close()

            board = read_kanban(root)

            self.assertEqual(board.count, 0)
            self.assertTrue(any("no readable tasks table" in w for w in board.warnings))

    def test_per_task_row_cap_is_enforced(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "todo", 1)])
            conn = sqlite3.connect(str(root / "kanban.db"))
            conn.executemany(
                "INSERT INTO task_comments (task_id, author, body, created_at) "
                "VALUES (?, ?, ?, ?)",
                [("t-1", "a", "b", i) for i in range(MAX_PER_TASK_ROWS + 5)],
            )
            conn.commit()
            conn.close()

            board = read_kanban(root)

            self.assertEqual(len(board.tasks[0].comments), MAX_PER_TASK_ROWS)
            self.assertTrue(any(">" in w for w in board.warnings))


class ChildTest(unittest.TestCase):
    def test_every_child_table_reaches_the_task(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "running", 1700000000)])
            conn = sqlite3.connect(str(root / "kanban.db"))
            conn.execute(
                "INSERT INTO task_comments (task_id, author, body, created_at) "
                "VALUES ('t-1', 'volta', 'nice', 1700000200)"
            )
            conn.execute(
                "INSERT INTO task_runs (task_id, status, started_at, outcome) "
                "VALUES ('t-1', 'done', 1700000100, 'completed')"
            )
            conn.execute(
                "INSERT INTO task_events (task_id, kind, payload, created_at) "
                "VALUES ('t-1', 'spawn', '{}', 1700000150)"
            )
            conn.execute(
                "INSERT INTO task_attachments (task_id, filename, stored_path, created_at) "
                "VALUES ('t-1', 'a.txt', '/x/a.txt', 1700000300)"
            )
            conn.execute(
                "INSERT INTO kanban_notify_subs (task_id, platform, chat_id, created_at) "
                "VALUES ('t-1', 'telegram', '123', 1700000400)"
            )
            conn.execute("INSERT INTO task_links VALUES ('p-0', 't-1')")
            conn.execute("INSERT INTO task_links VALUES ('t-1', 'c-0')")
            conn.commit()
            conn.close()

            task = read_kanban(root).tasks[0]

            self.assertEqual(len(task.comments), 1)
            self.assertEqual(len(task.runs), 1)
            self.assertEqual(len(task.events), 1)
            self.assertEqual(len(task.attachments), 1)
            self.assertEqual(len(task.notify_subs), 1)
            self.assertEqual(task.parents, ["p-0"])
            self.assertEqual(task.children, ["c-0"])
            self.assertEqual(task.child_row_count, 5)


class MappingTest(unittest.TestCase):
    def _mapped(self, board: HermesKanbanBoard) -> MappedAgent:
        snap = HermesAgentSnapshot(source_path="/x", kanban=board)
        out = MappedAgent()
        _map_jobs(snap, out)
        return out

    def test_status_collapses_onto_job_state(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            statuses = {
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
            _board(
                root,
                tasks=[
                    (f"t-{index}", "T", "", status, 1)
                    for index, status in enumerate(statuses)
                ],
            )
            out = self._mapped(read_kanban(root))

            by_title = {job.id: job for job in out.jobs}
            self.assertEqual(len(by_title), len(statuses))
            got = sorted(job.status for job in out.jobs)
            self.assertEqual(sorted(statuses.values()), got)

    def test_unknown_status_imports_as_non_active_history_with_a_warning(self) -> None:
        active = {"pending", "in_progress", "stuck"}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "something-new", 1)])

            out = self._mapped(read_kanban(root))

            self.assertNotIn(out.jobs[0].status, active)
            self.assertEqual(out.jobs[0].status, "failed")
            self.assertTrue(
                any("unknown status" in w and "t-1" in w for w in out.warnings),
                out.warnings,
            )

    def test_empty_status_imports_as_non_active_history_with_a_warning(self) -> None:
        active = {"pending", "in_progress", "stuck"}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "", 1)])

            out = self._mapped(read_kanban(root))

            self.assertNotIn(out.jobs[0].status, active)
            self.assertTrue(
                any("unknown status" in w and "t-1" in w for w in out.warnings),
                out.warnings,
            )

    def test_jobs_are_never_live_agent_work(self) -> None:
        """source must not be 'direct': the runtime would treat it as schedulable."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "running", 1)])
            job = self._mapped(read_kanban(root)).jobs[0]
            self.assertEqual(job.source, "hermes")
            self.assertNotIn(job.source, ("direct", "sandbox"))

    def test_success_is_only_set_for_a_finished_card(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(
                root,
                tasks=[
                    ("t-1", "open", "", "todo", 1),
                    ("t-2", "done", "", "done", 1),
                    ("t-3", "blocked", "", "blocked", 1),
                ],
            )
            jobs = {job.title: job for job in self._mapped(read_kanban(root)).jobs}
            self.assertIsNone(jobs["open"].success)
            self.assertTrue(jobs["done"].success)
            self.assertFalse(jobs["blocked"].success)

    def test_ids_are_deterministic_across_reads(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "todo", 1)])
            first = self._mapped(read_kanban(root)).jobs[0].id
            second = self._mapped(read_kanban(root)).jobs[0].id
            self.assertEqual(first, second)

    def test_every_child_row_becomes_an_event(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "running", 1700000000)])
            conn = sqlite3.connect(str(root / "kanban.db"))
            conn.execute(
                "INSERT INTO task_comments (task_id, author, body, created_at) "
                "VALUES ('t-1', 'volta', 'nice', 1700000200)"
            )
            conn.execute(
                "INSERT INTO task_runs (task_id, status, started_at) "
                "VALUES ('t-1', 'done', 1700000100)"
            )
            conn.execute("INSERT INTO task_links VALUES ('p-0', 't-1')")
            conn.commit()
            conn.close()

            job = self._mapped(read_kanban(root)).jobs[0]
            kinds = [event.event_type for event in job.events]

            self.assertIn("hermes_task", kinds)
            self.assertIn("hermes_comment", kinds)
            self.assertIn("hermes_run", kinds)
            self.assertIn("hermes_link_parent", kinds)
            self.assertEqual(len(job.events), 4)

    def test_link_events_without_a_timestamp_are_allowed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "todo", 1)])
            conn = sqlite3.connect(str(root / "kanban.db"))
            conn.execute("INSERT INTO task_links VALUES ('t-1', 'c-0')")
            conn.commit()
            conn.close()

            job = self._mapped(read_kanban(root)).jobs[0]
            child = next(e for e in job.events if e.event_type == "hermes_link_child")
            self.assertIsNone(child.created_at)

    def test_board_warnings_reach_the_mapped_agent(self) -> None:
        board = HermesKanbanBoard(source_path="/x/kanban.db", warnings=["no task_runs"])
        out = self._mapped(board)
        self.assertIn("kanban: no task_runs", out.warnings)

    def test_task_without_an_id_is_skipped_with_a_warning(self) -> None:
        board = HermesKanbanBoard(source_path="/x/kanban.db")
        from hermes_kawarimi.kanban import HermesKanbanTask

        board.tasks.append(HermesKanbanTask(id="", title="orphan"))
        out = self._mapped(board)
        self.assertEqual(out.jobs, [])
        self.assertTrue(any("no id" in w for w in out.warnings))

    def test_map_agent_includes_jobs_and_counts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _board(root, tasks=[("t-1", "T", "", "done", 1)])
            snap = HermesAgentSnapshot(source_path=str(root), kanban=read_kanban(root))
            mapped = map_agent(snap)
            self.assertEqual(mapped.counts()["jobs"], 1)
            self.assertEqual(mapped.counts()["job_events"], 1)


if __name__ == "__main__":
    unittest.main()
