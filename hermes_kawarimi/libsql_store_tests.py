"""Tests for the libSQL populate writer.

Every test runs against the schema the daemon itself creates: the base schema
and incremental migrations are read out of ``ic/src/db/libsql_migrations.rs``,
and the optional vector index is built the way
``ic/src/db/libsql/workspace.rs::ensure_vector_index`` builds it. That is the
only way a writer test can prove it maintains a real ``libsql_vector_idx``.

The suite skips when the ``libsql`` driver is absent; it is declared in
``hermes_kawarimi/requirements.txt`` and pinned for CI in
``.gitlab/requirements/python-tests.txt``.
"""

from __future__ import annotations

import json
import pathlib
import re
import shutil
import struct
import tempfile
import unittest
import uuid
from datetime import datetime, timezone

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

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
MIGRATIONS_RS = REPO_ROOT / "ic" / "src" / "db" / "libsql_migrations.rs"
WORKSPACE_RS = REPO_ROOT / "ic" / "src" / "db" / "libsql" / "workspace.rs"

DIMENSION = 3
OWNER = "owner1"


_ENTRY = re.compile(
    r'\(\s*(\d+),\s*"([a-z0-9_]+)",\s*(?://[^\n]*\n\s*)*'
    r'(?:r#"(.*?)"#|"((?:[^"\\]|\\.)*)")',
    re.S,
)


def _daemon_schema() -> tuple[str, list[tuple[int, str, str]]]:
    """The base schema and ``(version, name, sql)`` incremental migrations.

    Read straight out of the daemon's migration table so the writer is always
    exercised against the schema the runtime actually creates.
    """
    source = MIGRATIONS_RS.read_text()
    base = re.search(r'pub const SCHEMA: &str = r#"(.*?)"#;', source, re.S)
    if base is None:
        raise AssertionError(f"could not find the libSQL SCHEMA in {MIGRATIONS_RS}")
    section = source[source.index("pub const INCREMENTAL_MIGRATIONS") :]
    section = section[: section.index("/// Migrations whose ADD COLUMN")]
    migrations = [
        (int(version), name, raw or plain)
        for version, name, raw, plain in _ENTRY.findall(section)
    ]
    if not migrations:
        raise AssertionError(f"could not parse INCREMENTAL_MIGRATIONS in {MIGRATIONS_RS}")
    return base.group(1), migrations


def _column_exists(cur, table: str, column: str) -> bool:
    row = cur.execute(
        "SELECT 1 FROM pragma_table_info(?) WHERE name = ?", (table, column)
    ).fetchone()
    return row is not None


def _apply_incremental(cur, migrations: list[tuple[int, str, str]]) -> None:
    """Mirror ``run_incremental``: skip applied versions and existing columns."""
    for version, _name, sql in migrations:
        if cur.execute("SELECT 1 FROM _migrations WHERE version = ?", (version,)).fetchone():
            continue
        added = re.search(r"ALTER TABLE (\w+) ADD COLUMN (\w+)", sql)
        if added and _column_exists(cur, added.group(1), added.group(2)):
            pass  # the base schema already carries the column
        else:
            cur.executescript(sql)
        cur.execute(
            "INSERT INTO _migrations (version, name) VALUES (?, ?) "
            "ON CONFLICT (version) DO NOTHING",
            (version, _name),
        )


def _build_vector_index(cur, dimension: int) -> None:
    """Mirror ``ensure_vector_index``: F32_BLOB(N) plus the vector index."""
    cur.executescript(
        """
        DROP TRIGGER IF EXISTS memory_chunks_fts_insert;
        DROP TRIGGER IF EXISTS memory_chunks_fts_delete;
        DROP TRIGGER IF EXISTS memory_chunks_fts_update;
        DROP INDEX IF EXISTS idx_memory_chunks_embedding;
        DROP TABLE IF EXISTS memory_chunks_new;
        CREATE TABLE memory_chunks_new (
            _rowid INTEGER PRIMARY KEY AUTOINCREMENT,
            id TEXT NOT NULL UNIQUE,
            document_id TEXT NOT NULL REFERENCES memory_documents(id) ON DELETE CASCADE,
            chunk_index INTEGER NOT NULL,
            content TEXT NOT NULL,
            embedding F32_BLOB(%d),
            created_at TEXT NOT NULL DEFAULT (strftime('%%Y-%%m-%%dT%%H:%%M:%%fZ', 'now')),
            UNIQUE (document_id, chunk_index)
        );
        INSERT INTO memory_chunks_new
            (_rowid, id, document_id, chunk_index, content, embedding, created_at)
        SELECT _rowid, id, document_id, chunk_index, content, NULL, created_at
        FROM memory_chunks;
        DROP TABLE memory_chunks;
        ALTER TABLE memory_chunks_new RENAME TO memory_chunks;
        CREATE INDEX IF NOT EXISTS idx_memory_chunks_document ON memory_chunks(document_id);
        CREATE INDEX idx_memory_chunks_embedding
            ON memory_chunks(libsql_vector_idx(embedding));
        CREATE TRIGGER memory_chunks_fts_insert AFTER INSERT ON memory_chunks BEGIN
            INSERT INTO memory_chunks_fts(rowid, content) VALUES (new._rowid, new.content);
        END;
        CREATE TRIGGER memory_chunks_fts_delete AFTER DELETE ON memory_chunks BEGIN
            INSERT INTO memory_chunks_fts(memory_chunks_fts, rowid, content)
                VALUES ('delete', old._rowid, old.content);
        END;
        CREATE TRIGGER memory_chunks_fts_update AFTER UPDATE ON memory_chunks BEGIN
            INSERT INTO memory_chunks_fts(memory_chunks_fts, rowid, content)
                VALUES ('delete', old._rowid, old.content);
            INSERT INTO memory_chunks_fts(rowid, content) VALUES (new._rowid, new.content);
        END;
        """
        % dimension
    )
    cur.execute(
        "INSERT INTO _migrations (version, name) VALUES (0, ?) "
        "ON CONFLICT (version) DO UPDATE SET name = excluded.name",
        (str(dimension),),
    )


def _build_database(path: pathlib.Path, dimension: int | None = None) -> None:
    base, migrations = _daemon_schema()
    conn = libsql_store._connect(path)
    try:
        cur = conn.cursor()
        cur.executescript(base)
        _apply_incremental(cur, migrations)
        if dimension:
            _build_vector_index(cur, dimension)
        conn.commit()
    finally:
        conn.close()


def _vector(count: int) -> list[float]:
    return [round(0.1 * (index + 1), 3) for index in range(count)]


def _embeddings(dimension: int = DIMENSION) -> EmbeddingSettings:
    return EmbeddingSettings(
        enabled=True,
        provider="openai",
        model="test-model",
        dimension=dimension,
        base_url="http://localhost",
        api_key="test-key",
    )


def _agent() -> MappedAgent:
    conversation_id = str(uuid.uuid4())
    return MappedAgent(
        memory_docs=[
            MappedMemoryDoc(
                path="notes/a.md", content="hello world " * 200, metadata={"topic": "t"}
            ),
            MappedMemoryDoc(path="notes/empty.md", content=""),
        ],
        conversations=[
            MappedConversation(
                id=conversation_id,
                channel="web",
                thread_id=None,
                started_at=datetime(2026, 1, 1, tzinfo=timezone.utc),
                last_activity=datetime(2026, 1, 2, tzinfo=timezone.utc),
                metadata={"hermes_session_id": "s1"},
                messages=[
                    MappedMessage(
                        id=str(uuid.uuid4()),
                        conversation_id=conversation_id,
                        role="user",
                        content="hi",
                        created_at=datetime(2026, 1, 1, tzinfo=timezone.utc),
                    )
                ],
            )
        ],
        jobs=[
            MappedJob(
                id=str(uuid.uuid4()),
                title="t",
                description="d",
                status="done",
                created_at=datetime(2026, 1, 1, tzinfo=timezone.utc),
                success=True,
                events=[
                    MappedJobEvent(
                        id=1,
                        event_type="created",
                        data={"a": 1},
                        created_at=datetime(2026, 1, 1, tzinfo=timezone.utc),
                    )
                ],
            )
        ],
        settings=[MappedSetting(key="k", value={"v": 1})],
        secrets=[MappedSecret(name="api_key", value="s3cret", provider="openai")],
    )


class _LibSqlTestCase(unittest.TestCase):
    """A temporary tenant database built from the daemon's own schema."""

    dimension: int | None = DIMENSION

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = pathlib.Path(self._tmp.name)
        self.primary = self.root / "lunarwing.db"
        _build_database(self.primary, self.dimension)

    def connect(self, path: pathlib.Path | None = None):
        conn = libsql_store._connect(path or self.primary)
        self.addCleanup(conn.close)
        return conn

    def rows(self, sql: str, params: tuple = (), path: pathlib.Path | None = None) -> list:
        return self.connect(path).execute(sql, params).fetchall()

    def populate(self, agent: MappedAgent | None = None, **kwargs) -> dict[str, int]:
        kwargs.setdefault("embeddings", _embeddings() if self.dimension else None)
        kwargs.setdefault("require_indexed_vectors", bool(self.dimension))
        warnings: list[str] = kwargs.setdefault("warnings", [])
        self.last_warnings = warnings
        return libsql_store.populate(
            self.primary, OWNER, agent or _agent(), **kwargs
        )


class DriverTest(unittest.TestCase):
    def test_driver_presence_is_reported(self) -> None:
        self.assertIsInstance(libsql_store.driver_available(), bool)

    def test_standard_sqlite3_cannot_maintain_the_vector_index(self) -> None:
        """Why the driver is required: sqlite3 has no ``libsql_vector_idx``."""
        import sqlite3

        conn = sqlite3.connect(":memory:")
        self.addCleanup(conn.close)
        with self.assertRaises(sqlite3.OperationalError) as caught:
            conn.execute("CREATE TABLE t (embedding BLOB)")
            conn.execute("CREATE INDEX idx ON t(libsql_vector_idx(embedding))")
        self.assertIn("libsql_vector_idx", str(caught.exception))

    def test_resolve_path_prefers_the_explicit_setting(self) -> None:
        self.assertEqual(
            libsql_store.resolve_path({"LIBSQL_PATH": "/srv/t/db", "LUNARWING_BASE_DIR": "/x"}),
            pathlib.Path("/srv/t/db"),
        )

    def test_resolve_path_falls_back_to_the_base_dir(self) -> None:
        self.assertEqual(
            libsql_store.resolve_path({"LUNARWING_BASE_DIR": "/srv/t"}),
            pathlib.Path("/srv/t/lunarwing.db"),
        )

    def test_resolve_path_without_either_setting_is_an_error(self) -> None:
        with self.assertRaises(libsql_store.LibSqlStoreError):
            libsql_store.resolve_path({})

    def test_remote_replica_is_detected_from_the_url(self) -> None:
        self.assertTrue(libsql_store.remote_replica_requested({"LIBSQL_URL": "libsql://x"}))
        self.assertFalse(libsql_store.remote_replica_requested({"LIBSQL_URL": "  "}))

    def test_timestamps_match_the_runtime_format(self) -> None:
        moment = datetime(2026, 1, 2, 3, 4, 5, 678901, tzinfo=timezone.utc)
        self.assertEqual(libsql_store._fmt_ts(moment), "2026-01-02T03:04:05.678Z")
        self.assertIsNone(libsql_store._fmt_opt_ts(None))

    def test_f32_blob_is_little_endian(self) -> None:
        self.assertEqual(
            libsql_store.f32_blob([1.0, 2.0]), struct.pack("<2f", 1.0, 2.0)
        )


@unittest.skipUnless(
    libsql_store.driver_available(), "the libsql driver is not installed"
)
class SchemaTest(_LibSqlTestCase):
    def test_daemon_schema_creates_the_sentinel_table(self) -> None:
        self.assertTrue(
            self.rows(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_documents'"
            )
        )

    def test_incremental_migrations_add_the_outbox_marker(self) -> None:
        self.assertTrue(
            self.rows("SELECT 1 FROM pragma_table_info('memory_documents') WHERE name='indexed_at'")
        )

    def test_vector_index_is_created_with_the_recorded_dimension(self) -> None:
        cur = self.connect().cursor()
        self.assertEqual(libsql_store.vector_index_dimension(cur), DIMENSION)
        self.assertTrue(libsql_store.vector_index_present(cur))

    def test_unindexed_tenant_reports_no_dimension(self) -> None:
        path = self.root / "plain.db"
        _build_database(path)
        cur = libsql_store._connect(path).cursor()
        self.addCleanup(cur.close)
        self.assertIsNone(libsql_store.vector_index_dimension(cur))
        self.assertFalse(libsql_store.vector_index_present(cur))


@unittest.skipUnless(
    libsql_store.driver_available(), "the libsql driver is not installed"
)
class PopulateTest(_LibSqlTestCase):
    def setUp(self) -> None:
        super().setUp()
        self._real_embed = libsql_store.embed_batch
        libsql_store.embed_batch = lambda _settings, texts: [_vector(DIMENSION) for _ in texts]
        self.addCleanup(setattr, libsql_store, "embed_batch", self._real_embed)

    def test_counts_and_rows_land(self) -> None:
        counts = self.populate()
        self.assertEqual(counts["memory_docs"], 2)
        self.assertEqual(counts["conversations"], 1)
        self.assertEqual(counts["jobs"], 1)
        self.assertEqual(counts["job_events"], 1)
        self.assertEqual(counts["settings"], 1)
        self.assertEqual(counts["chunks"], 1)
        self.assertEqual(counts["embedded_chunks"], 1)

    def test_chunks_bind_exactly_dimension_times_four_bytes(self) -> None:
        self.populate()
        lengths = self.rows("SELECT length(embedding) FROM memory_chunks")
        self.assertEqual([row[0] for row in lengths], [DIMENSION * 4])

    def test_indexed_vector_write_is_searchable(self) -> None:
        self.populate()
        hits = self.rows(
            "SELECT id FROM vector_top_k('idx_memory_chunks_embedding', vector(?), 3)",
            (libsql_store.f32_blob(_vector(DIMENSION)),),
        )
        self.assertEqual(len(hits), 1)

    def test_full_text_projection_is_searchable(self) -> None:
        self.populate()
        hits = self.rows(
            "SELECT COUNT(*) FROM memory_chunks_fts WHERE memory_chunks_fts MATCH 'hello'"
        )
        self.assertEqual(hits[0][0], 1)

    def test_documents_are_stamped_as_indexed(self) -> None:
        self.populate()
        rows = self.rows(
            "SELECT path, indexed_at IS NOT NULL FROM memory_documents ORDER BY path"
        )
        self.assertEqual(rows, [("notes/a.md", 1), ("notes/empty.md", 0)])

    def test_json_columns_round_trip(self) -> None:
        self.populate()
        self.assertEqual(self.rows("SELECT value FROM settings")[0][0], '{"v": 1}')
        metadata = self.rows("SELECT metadata FROM memory_documents WHERE path = 'notes/a.md'")
        self.assertEqual(json.loads(metadata[0][0])["kawarimi_index_version"], 1)

    def test_job_event_trail_is_written(self) -> None:
        self.populate()
        self.assertEqual(self.rows("SELECT COUNT(*) FROM job_events")[0][0], 1)

    def test_wrong_dimension_vector_leaves_the_chunk_unembedded(self) -> None:
        """A real index rejects a mismatched vector; the import must not abort."""
        libsql_store.embed_batch = lambda _s, texts: [_vector(DIMENSION + 1) for _ in texts]
        counts = self.populate()
        self.assertEqual(counts["embedded_chunks"], 0)
        self.assertEqual(counts["chunks"], 1)
        self.assertIn("vector index expects", " ".join(self.last_warnings))
        self.assertEqual(self.rows("SELECT COUNT(embedding) FROM memory_chunks")[0][0], 0)

    def test_missing_index_is_refused_when_vectors_are_required(self) -> None:
        path = self.root / "plain.db"
        _build_database(path)
        with self.assertRaises(libsql_store.LibSqlStoreError) as caught:
            libsql_store.populate(
                path, OWNER, _agent(), embeddings=_embeddings(), require_indexed_vectors=True
            )
        self.assertIn("idx_memory_chunks_embedding", str(caught.exception))

    def test_dimension_mismatch_with_the_index_is_refused(self) -> None:
        with self.assertRaises(libsql_store.LibSqlStoreError) as caught:
            libsql_store.populate(
                self.primary,
                OWNER,
                _agent(),
                embeddings=_embeddings(DIMENSION + 1),
                require_indexed_vectors=True,
            )
        self.assertIn("does not match", str(caught.exception))

    def test_identical_reimport_writes_no_chunks_and_no_duplicates(self) -> None:
        agent = _agent()
        self.populate(agent)
        second = self.populate(agent)
        self.assertEqual(second["chunks"], 0)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM memory_chunks")[0][0], 1)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM memory_documents")[0][0], 2)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM job_events")[0][0], 1)

    def test_identical_reimport_keeps_documents_indexed(self) -> None:
        agent = _agent()
        self.populate(agent)
        self.populate(agent)
        rows = self.rows(
            "SELECT path, indexed_at IS NOT NULL FROM memory_documents ORDER BY path"
        )
        self.assertEqual(rows, [("notes/a.md", 1), ("notes/empty.md", 0)])

    def test_content_change_rewrites_the_projection(self) -> None:
        agent = _agent()
        self.populate(agent)
        agent.memory_docs[0].content = "different content " * 50
        counts = self.populate(agent)
        self.assertEqual(counts["chunks"], 1)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM memory_chunks")[0][0], 1)
        self.assertIn(
            "different content",
            self.rows("SELECT content FROM memory_chunks")[0][0],
        )

    def test_null_agent_duplicate_document_does_not_raise(self) -> None:
        """The expression index is the uniqueness; a column-list target cannot name it."""
        agent = _agent()
        self.populate(agent)
        agent.memory_docs.append(MappedMemoryDoc(path="notes/a.md", content="hello world " * 200))
        self.populate(agent)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM memory_documents")[0][0], 2)

    def test_retired_messages_are_deleted(self) -> None:
        from hermes_kawarimi.mapper import message_row_id

        agent = _agent()
        conversation = agent.conversations[0]
        retired = message_row_id("s1", 42)
        conversation.messages.append(
            MappedMessage(
                id=retired,
                conversation_id=conversation.id,
                role="tool",
                content="consumed",
                created_at=datetime(2026, 1, 1, tzinfo=timezone.utc),
            )
        )
        self.populate(agent)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM conversation_messages")[0][0], 2)
        conversation.retired_message_ids = [42]
        conversation.messages = [m for m in conversation.messages if m.id != retired]
        self.populate(agent)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM conversation_messages")[0][0], 1)

    def test_failed_statement_rolls_the_whole_import_back(self) -> None:
        broken = MappedAgent(
            memory_docs=[MappedMemoryDoc(path="x.md", content="c")],
            settings=[MappedSetting(key="k", value=object())],
        )
        with self.assertRaises(TypeError):
            libsql_store.populate(self.primary, OWNER, broken, embeddings=None)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM memory_documents")[0][0], 0)

    def test_secrets_are_encrypted_and_upserted(self) -> None:
        agent = _agent()
        stored, warnings = libsql_store.insert_secrets(
            self.primary, "0" * 64, OWNER, agent
        )
        self.assertEqual((stored, warnings), (1, []))
        self.assertEqual(self.rows("SELECT COUNT(*) FROM secrets")[0][0], 1)
        libsql_store.insert_secrets(self.primary, "0" * 64, OWNER, agent)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM secrets")[0][0], 1)

    def test_invalid_secret_name_is_a_warning_not_a_failure(self) -> None:
        agent = MappedAgent(secrets=[MappedSecret(name="bad name!", value="v")])
        stored, warnings = libsql_store.insert_secrets(
            self.primary, "0" * 64, OWNER, agent
        )
        self.assertEqual(stored, 0)
        self.assertIn("not stored", warnings[0])


@unittest.skipUnless(
    libsql_store.driver_available(), "the libsql driver is not installed"
)
class ReplicaTest(_LibSqlTestCase):
    def setUp(self) -> None:
        super().setUp()
        self._real_embed = libsql_store.embed_batch
        libsql_store.embed_batch = lambda _settings, texts: [_vector(DIMENSION) for _ in texts]
        self.addCleanup(setattr, libsql_store, "embed_batch", self._real_embed)
        self.populate()
        self.replica = self.root / "replica.db"
        shutil.copy(self.primary, self.replica)

    def test_fresh_replica_matches_the_primary(self) -> None:
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertTrue(report.in_sync, report.differences)

    def test_same_id_content_change_is_detected(self) -> None:
        conn = self.connect()
        conn.execute("UPDATE memory_chunks SET content = 'changed' WHERE chunk_index = 0")
        conn.commit()
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertFalse(report.in_sync)
        self.assertIn("notes/a.md", report.differences[0])

    def test_row_count_difference_is_reported(self) -> None:
        conn = self.connect(self.replica)
        conn.execute("DELETE FROM job_events")
        conn.commit()
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertFalse(report.in_sync)
        self.assertIn("job_events", report.differences[0])

    def test_missing_table_is_reported_not_raised(self) -> None:
        conn = self.connect(self.replica)
        conn.execute("DROP TABLE settings")
        conn.commit()
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertFalse(report.in_sync)
        self.assertIn("settings", " ".join(report.differences))


if __name__ == "__main__":
    unittest.main()
