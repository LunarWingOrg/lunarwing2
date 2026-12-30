"""Tests for the libSQL populate path, against a real SQLite database.

The schema is taken from ``ic/src/db/libsql_migrations.rs`` rather than
hand-written, so these tests fail if the runtime's libSQL schema and this
writer ever disagree about a column, a type or a constraint.
"""

from __future__ import annotations

import json
import sqlite3
import tempfile
import unittest
from unittest import mock
from datetime import datetime, timezone
from pathlib import Path

from hermes_kawarimi import libsql_store
from hermes_kawarimi.embeddings import EmbeddingSettings
from hermes_kawarimi.model import (
    MappedAgent,
    MappedConversation,
    MappedJob,
    MappedJobEvent,
    MappedMemoryDoc,
    MappedMessage,
    MappedSecret,
    MappedSetting,
)

MIGRATIONS = Path(__file__).resolve().parents[1] / "ic" / "src" / "db" / "libsql_migrations.rs"
NOW = datetime(2024, 1, 1, tzinfo=timezone.utc)


def _schema_sql() -> str:
    """The initial libSQL schema, plus the later ``indexed_at`` migration."""
    text = MIGRATIONS.read_text(encoding="utf-8")
    start = text.index("CREATE TABLE IF NOT EXISTS _migrations")
    body = text[start : text.index('"#;', start)]
    # V27 (memory_index_outbox) is applied by a later migration function.
    return body + "\nALTER TABLE memory_documents ADD COLUMN indexed_at TEXT;\n"


def _database(tmp: str) -> Path:
    path = Path(tmp) / "lunarwing.db"
    conn = sqlite3.connect(str(path))
    conn.executescript(_schema_sql())
    conn.commit()
    conn.close()
    return path


def _mapped() -> MappedAgent:
    conv = MappedConversation(
        id="c1",
        channel="cli",
        thread_id="t1",
        started_at=NOW,
        last_activity=NOW,
        metadata={"imported_from": "hermes", "hermes_session_id": "s1"},
    )
    conv.messages = [
        MappedMessage(id="m1", conversation_id="c1", role="user", content="hi", created_at=NOW),
        MappedMessage(id="m2", conversation_id="c1", role="assistant", content="yo", created_at=NOW),
    ]
    conv.retired_message_ids = [7]
    job = MappedJob(
        id="j1",
        title="Ship",
        description="do it",
        status="completed",
        created_at=NOW,
        started_at=NOW,
        completed_at=NOW,
        success=True,
        repair_attempts=2,
        failure_reason="boom",
        estimated_time_secs=600,
    )
    job.events = [
        MappedJobEvent(id=1, event_type="hermes_task", data={"task_id": "t1"}, created_at=NOW),
        MappedJobEvent(id=2, event_type="hermes_link_parent", data={"task_id": "p0"}),
    ]
    return MappedAgent(
        memory_docs=[
            MappedMemoryDoc(path="SOUL.md", content="word " * 500),
            MappedMemoryDoc(path="engine/.runtime/state.json", content="internal"),
        ],
        conversations=[conv],
        jobs=[job],
        secrets=[MappedSecret(name="anthropic_api_key", value="sk-x", provider="anthropic")],
        settings=[MappedSetting(key="hermes.model", value="sonnet")],
    )


class ResolvePathTest(unittest.TestCase):
    def test_explicit_path_wins(self) -> None:
        path = libsql_store.resolve_path(
            {"LIBSQL_PATH": "/srv/t/db.sqlite", "LUNARWING_BASE_DIR": "/srv/t"}
        )
        self.assertEqual(path, Path("/srv/t/db.sqlite"))

    def test_base_dir_default_matches_the_runtime(self) -> None:
        path = libsql_store.resolve_path({"LUNARWING_BASE_DIR": "/srv/t/state"})
        self.assertEqual(path, Path("/srv/t/state/lunarwing.db"))

    def test_neither_is_an_error(self) -> None:
        with self.assertRaises(ValueError):
            libsql_store.resolve_path({})

    def test_remote_replica_is_detected(self) -> None:
        self.assertFalse(libsql_store.remote_replica_requested({}))
        self.assertTrue(
            libsql_store.remote_replica_requested({"LIBSQL_URL": "libsql://x.turso.io"})
        )


class SchemaWaitTest(unittest.TestCase):
    def test_returns_once_the_sentinel_table_exists(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = _database(tmp)
            libsql_store.wait_for_schema(path, 5)

    def test_missing_file_times_out(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(TimeoutError):
                libsql_store.wait_for_schema(Path(tmp) / "absent.db", 1)


class PopulateTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.path = _database(self._tmp.name)
        self.mapped = _mapped()
        self.warnings: list[str] = []

    def _populate(self) -> dict[str, int]:
        return libsql_store.populate(
            self.path, "owner-1", self.mapped, warnings=self.warnings
        )

    def _query(self, sql: str, params: tuple = ()) -> list[tuple]:
        conn = sqlite3.connect(str(self.path))
        try:
            return conn.execute(sql, params).fetchall()
        finally:
            conn.close()

    def test_counts_cover_every_mapped_row(self) -> None:
        counts = self._populate()
        self.assertEqual(counts["memory_docs"], 2)
        self.assertEqual(counts["conversations"], 1)
        self.assertEqual(counts["messages"], 2)
        self.assertEqual(counts["settings"], 1)
        self.assertEqual(counts["jobs"], 1)
        self.assertEqual(counts["job_events"], 2)

    def test_timestamps_use_the_runtime_text_format(self) -> None:
        self._populate()
        rows = self._query("SELECT started_at, last_activity FROM conversations")
        self.assertEqual(rows[0], ("2024-01-01T00:00:00.000Z", "2024-01-01T00:00:00.000Z"))
        (created,) = self._query("SELECT created_at FROM conversation_messages LIMIT 1")
        self.assertEqual(created[0], "2024-01-01T00:00:00.000Z")

    def test_json_columns_are_text_json(self) -> None:
        self._populate()
        (metadata,) = self._query("SELECT metadata FROM conversations")
        self.assertEqual(json.loads(metadata[0])["imported_from"], "hermes")
        (value,) = self._query("SELECT value FROM settings WHERE key = 'hermes.model'")
        self.assertEqual(json.loads(value[0]), "sonnet")

    def test_jobs_are_not_live_agent_work(self) -> None:
        self._populate()
        rows = self._query("SELECT source, status, success, repair_attempts FROM agent_jobs")
        self.assertEqual(rows, [("hermes", "completed", 1, 2)])

    def test_job_events_survive_with_and_without_a_timestamp(self) -> None:
        self._populate()
        rows = self._query("SELECT event_type, created_at FROM job_events ORDER BY id")
        self.assertEqual([row[0] for row in rows], ["hermes_task", "hermes_link_parent"])
        self.assertEqual(rows[0][1], "2024-01-01T00:00:00.000Z")
        self.assertTrue(rows[1][1], "a timestamp-less event gets the column default")

    def test_retired_message_rows_are_deleted_by_id(self) -> None:
        self._populate()
        ids = {row[0] for row in self._query("SELECT id FROM conversation_messages")}
        self.assertEqual(ids, {"m1", "m2"})

    def test_engine_runtime_paths_get_no_chunk_projection(self) -> None:
        self._populate()
        rows = self._query(
            "SELECT d.path, COUNT(c.id) FROM memory_documents d "
            "LEFT JOIN memory_chunks c ON c.document_id = d.id GROUP BY d.path"
        )
        by_path = {path: count for path, count in rows}
        self.assertEqual(by_path["engine/.runtime/state.json"], 0)
        self.assertGreater(by_path["SOUL.md"], 0)

    def test_changed_documents_are_stamped_indexed(self) -> None:
        self._populate()
        rows = self._query("SELECT path, indexed_at IS NOT NULL FROM memory_documents")
        by_path = {path: stamped for path, stamped in rows}
        self.assertTrue(by_path["SOUL.md"])

    def test_reimport_is_idempotent(self) -> None:
        self._populate()
        before = (
            self._query("SELECT COUNT(*) FROM memory_documents")[0][0],
            self._query("SELECT COUNT(*) FROM conversation_messages")[0][0],
            self._query("SELECT COUNT(*) FROM agent_jobs")[0][0],
            self._query("SELECT COUNT(*) FROM job_events")[0][0],
            self._query("SELECT COUNT(*) FROM memory_chunks")[0][0],
        )
        self._populate()
        after = (
            self._query("SELECT COUNT(*) FROM memory_documents")[0][0],
            self._query("SELECT COUNT(*) FROM conversation_messages")[0][0],
            self._query("SELECT COUNT(*) FROM agent_jobs")[0][0],
            self._query("SELECT COUNT(*) FROM job_events")[0][0],
            self._query("SELECT COUNT(*) FROM memory_chunks")[0][0],
        )
        self.assertEqual(before, after)

    def test_unchanged_documents_are_not_rechunked(self) -> None:
        self._populate()
        second = self._populate()
        self.assertEqual(second["chunks"], 0, "an unchanged row keeps its projection")

    def test_embedding_failure_leaves_chunks_unembedded(self) -> None:
        settings = EmbeddingSettings(
            enabled=True,
            provider="openai",
            dimension=3,
            base_url="http://127.0.0.1:9",
            api_key="sk-secret",
        )
        counts = libsql_store.populate(
            self.path, "owner-1", self.mapped, embeddings=settings, warnings=self.warnings
        )
        self.assertGreater(counts["chunks"], 0)
        self.assertEqual(counts["embedded_chunks"], 0)
        self.assertTrue(any("left unembedded" in w for w in self.warnings))
        self.assertNotIn("sk-secret", " ".join(self.warnings))
        (nulls,) = self._query("SELECT COUNT(*) FROM memory_chunks WHERE embedding IS NULL")
        self.assertEqual(nulls[0], counts["chunks"])

    def test_embeddings_are_stored_as_little_endian_f32(self) -> None:
        settings = EmbeddingSettings(enabled=True, provider="ollama", dimension=2)
        with mock.patch(
            "hermes_kawarimi.libsql_store.embed_batch", return_value=[[1.0, 2.0]]
        ):
            counts = libsql_store.populate(
                self.path, "owner-1", self.mapped, embeddings=settings, warnings=[]
            )
        self.assertEqual(counts["embedded_chunks"], counts["chunks"])
        rows = self._query("SELECT embedding FROM memory_chunks WHERE embedding IS NOT NULL")
        self.assertEqual(rows[0][0], b"\x00\x00\x80?\x00\x00\x00@")

    def test_a_failing_write_rolls_back(self) -> None:
        broken = _mapped()
        # An unbindable value for a TEXT column: sqlite3 refuses the statement
        # after the documents have already been written in the same transaction.
        broken.conversations[0].channel = {"not": "text"}
        with self.assertRaises(sqlite3.Error):
            libsql_store.populate(self.path, "owner-1", broken, warnings=[])
        self.assertEqual(self._query("SELECT COUNT(*) FROM memory_documents")[0][0], 0)
        self.assertEqual(self._query("SELECT COUNT(*) FROM memory_chunks")[0][0], 0)


class SecretTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.path = _database(self._tmp.name)
        self.mapped = _mapped()

    def test_secrets_are_encrypted_and_upserted(self) -> None:
        stored, warnings = libsql_store.insert_secrets(
            self.path, "0" * 64, "owner-1", self.mapped
        )
        self.assertEqual(stored, 1)
        self.assertEqual(warnings, [])

        conn = sqlite3.connect(str(self.path))
        try:
            rows = conn.execute(
                "SELECT name, provider, encrypted_value, key_salt FROM secrets"
            ).fetchall()
        finally:
            conn.close()
        self.assertEqual(rows[0][0], "anthropic_api_key")
        self.assertEqual(rows[0][1], "anthropic")
        self.assertNotIn(b"sk-x", rows[0][2], "the plaintext must not be stored")

        again, _ = libsql_store.insert_secrets(
            self.path, "0" * 64, "owner-1", self.mapped
        )
        self.assertEqual(again, 1)
        conn = sqlite3.connect(str(self.path))
        try:
            count = conn.execute("SELECT COUNT(*) FROM secrets").fetchone()[0]
        finally:
            conn.close()
        self.assertEqual(count, 1, "a re-import must upsert, not duplicate")

    def test_an_invalid_name_is_a_warning_not_a_failure(self) -> None:
        self.mapped.secrets = [MappedSecret(name="bad name!", value="v")]
        stored, warnings = libsql_store.insert_secrets(
            self.path, "0" * 64, "owner-1", self.mapped
        )
        self.assertEqual(stored, 0)
        self.assertTrue(any("not stored" in w for w in warnings))


if __name__ == "__main__":
    unittest.main()
