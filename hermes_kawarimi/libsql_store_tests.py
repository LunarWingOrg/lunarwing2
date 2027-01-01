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
from contextlib import closing
from datetime import datetime, timezone
from unittest import mock

from hermes_kawarimi import libsql_store, loader
from hermes_kawarimi.config import ImportPlan
from hermes_kawarimi.embeddings import CHUNK_SIZE, EmbeddingSettings
from hermes_kawarimi.kanban import HermesKanbanBoard, HermesKanbanTask
from hermes_kawarimi.mapper import map_agent, message_row_id
from hermes_kawarimi.model import (
    HermesAgentSnapshot,
    HermesMessage,
    HermesSession,
    MappedAgent,
    MappedConversation,
    MappedJob,
    MappedJobEvent,
    MappedMemoryDoc,
    MappedMessage,
    MappedSecret,
    MappedSetting,
)
from lunarwing_mt_onboard.provisioner import PhaseResult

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
        # Repeated searches must release each reader before opening the next.
        with closing(libsql_store._connect(path or self.primary)) as conn:
            return conn.execute(sql, params).fetchall()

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

    def test_resolve_path_reads_padding_the_way_the_daemon_does(self) -> None:
        """Preserve the raw path here; managed imports reject relative paths."""
        self.assertEqual(
            libsql_store.resolve_path({"LIBSQL_PATH": " /srv/t/db "}),
            pathlib.Path(" /srv/t/db "),
        )
        self.assertEqual(
            libsql_store.resolve_path({"LUNARWING_BASE_DIR": " /srv/t "}),
            pathlib.Path(" /srv/t /lunarwing.db"),
        )

    def test_empty_path_falls_through_like_optional_env(self) -> None:
        self.assertEqual(
            libsql_store.resolve_path({"LIBSQL_PATH": "", "LUNARWING_BASE_DIR": "/srv/t"}),
            pathlib.Path("/srv/t/lunarwing.db"),
        )

    def test_remote_replica_is_detected_from_the_url(self) -> None:
        self.assertTrue(libsql_store.remote_replica_requested({"LIBSQL_URL": "libsql://x"}))
        self.assertFalse(libsql_store.remote_replica_requested({"LIBSQL_URL": ""}))
        self.assertFalse(libsql_store.remote_replica_requested({}))

    def test_whitespace_url_is_still_a_replica_request(self) -> None:
        """The runtime only skips an empty value; ``is_some()`` then demands a token."""
        self.assertTrue(libsql_store.remote_replica_requested({"LIBSQL_URL": "  "}))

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
    def test_rows_closes_each_read_before_test_cleanup(self) -> None:
        with mock.patch.object(libsql_store, "_connect") as connect:
            conn = connect.return_value
            fetch = conn.execute.return_value.fetchall
            fetch.return_value = [(1,)]
            self.assertEqual(self.rows("SELECT 1"), [(1,)])
            conn.close.assert_called_once_with()

            conn.close.reset_mock()
            fetch.side_effect = ValueError("failed read")
            with self.assertRaisesRegex(ValueError, "failed read"):
                self.rows("SELECT 1")
            conn.close.assert_called_once_with()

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
        cur = self.connect(path).cursor()
        self.addCleanup(cur.close)
        self.assertIsNone(libsql_store.vector_index_dimension(cur))
        self.assertFalse(libsql_store.vector_index_present(cur))


@unittest.skipUnless(
    libsql_store.driver_available(), "the libsql driver is not installed"
)
class ManagedImportTest(_LibSqlTestCase):
    # mt-admin leaves embeddings disabled on a fresh tenant. The daemon
    # migrates the full-text tables but skips ensure_vector_index().
    dimension = None

    def _stage(self, agent: MappedAgent, **overrides: str) -> loader.ImportResult:
        env = {
            "DATABASE_BACKEND": "libsql",
            "LUNARWING_MT_DATABASE_BACKEND": "libsql-local",
            "LIBSQL_PATH": str(self.primary),
            "LUNARWING_BASE_DIR": str(self.root),
            "LUNARWING_OWNER_ID": OWNER,
            "SECRETS_MASTER_KEY": "0" * 64,
            **overrides,
        }
        plan = ImportPlan(
            tenant=OWNER, source=str(self.root), database_backend="libsql-local", apply=True
        )
        phase = PhaseResult(name="mt", returncode=0)
        with (
            mock.patch.object(loader, "ensure_mt_admin", return_value="mt"),
            mock.patch.object(loader, "run_command", return_value=phase),
            mock.patch.object(loader.secrets_ops, "parse_tenant_env", return_value=env),
        ):
            return loader.run_import(plan, agent)

    def test_default_import_is_searchable_and_replays_without_vectors(self) -> None:
        agent = _agent()
        for expected_chunks in (1, 0):
            result = self._stage(agent)
            self.assertTrue(result.ok, result.error)
            self.assertTrue(result.staged)
            self.assertEqual(result.counts["chunks"], expected_chunks)
            self.assertEqual(result.counts["embedded_chunks"], 0)
            self.assertEqual(result.counts["secrets"], 1)
            hits = self.rows(
                "SELECT d.user_id, d.path, c.embedding FROM memory_chunks_fts f "
                "JOIN memory_chunks c ON c._rowid = f.rowid "
                "JOIN memory_documents d ON d.id = c.document_id "
                "WHERE memory_chunks_fts MATCH 'hello'"
            )
            self.assertEqual(hits, [(OWNER, "notes/a.md", None)])

    def test_enabled_embeddings_still_require_an_index_before_writing(self) -> None:
        result = self._stage(_agent(), EMBEDDING_ENABLED="true")
        self.assertFalse(result.ok)
        self.assertIn("idx_memory_chunks_embedding", result.error or "")
        self.assertEqual(self.rows("SELECT COUNT(*) FROM memory_documents"), [(0,)])

    def test_relative_skill_path_stops_import_before_startup_or_writes(self) -> None:
        with mock.patch.object(loader, "_quiesce_for_populate") as quiesce:
            result = self._stage(_agent(), SKILLS_DIR=" /srv/t/skills")
        self.assertFalse(result.ok)
        self.assertIn("SKILLS_DIR", result.error or "")
        quiesce.assert_not_called()
        self.assertEqual(self.rows("SELECT COUNT(*) FROM memory_documents"), [(0,)])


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

    def test_bad_provider_vector_leaves_only_its_document_unembedded(self) -> None:
        """Exercise the real validator and writer with only the HTTP call stubbed."""
        libsql_store.embed_batch = self._real_embed
        good = _vector(DIMENSION)
        batch = [good, good[:-1], good]
        for provider, invalid, valid in (
            (
                "openai",
                {"data": [{"embedding": v} for v in batch]},
                {"data": [{"embedding": good}]},
            ),
            ("ollama", {"embeddings": batch}, {"embeddings": [good]}),
        ):
            with self.subTest(provider=provider):
                settings = _embeddings()
                settings.provider = provider
                first = MappedMemoryDoc(f"{provider}/a.md", "word " * (2 * CHUNK_SIZE))
                second = MappedMemoryDoc(f"{provider}/b.md", "next")
                with mock.patch("hermes_kawarimi.embeddings._post", side_effect=[invalid, valid]):
                    self.populate(MappedAgent(memory_docs=[first, second]), embeddings=settings)
                self.assertEqual(len(self.last_warnings), 1)
                self.assertIn("chunks left unembedded", self.last_warnings[0])
                self.assertEqual(
                    self.rows(
                        "SELECT d.path, COUNT(*), COUNT(c.embedding) FROM memory_chunks c "
                        "JOIN memory_documents d ON d.id = c.document_id "
                        "WHERE d.path IN (?, ?) GROUP BY d.path ORDER BY d.path",
                        (first.path, second.path),
                    ),
                    [(first.path, 3, 0), (second.path, 1, 1)],
                )

    def test_wrong_dimension_vector_leaves_the_chunk_unembedded(self) -> None:
        """Bypass provider validation to exercise the writer's per-vector guard."""
        good = _vector(DIMENSION)
        libsql_store.embed_batch = lambda _s, texts: [good, _vector(DIMENSION + 1), good]
        doc = MappedMemoryDoc("notes/a.md", "word " * (2 * CHUNK_SIZE))
        counts = self.populate(MappedAgent(memory_docs=[doc]))
        self.assertEqual(counts["embedded_chunks"], 2)
        self.assertEqual(counts["chunks"], 3)
        self.assertIn("vector index expects", " ".join(self.last_warnings))
        self.assertEqual(
            self.rows("SELECT embedding IS NULL FROM memory_chunks ORDER BY chunk_index"),
            [(0,), (1,), (0,)],
        )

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
        # Replacing a job's history may allocate new event IDs on replay.
        history = "SELECT job_id, event_type, data, created_at FROM job_events ORDER BY id"
        events = self.rows(history)
        self.assertEqual(len(events), 1)
        second = self.populate(agent)
        self.assertEqual(second["chunks"], 0)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM memory_chunks")[0][0], 1)
        self.assertEqual(self.rows("SELECT COUNT(*) FROM memory_documents")[0][0], 2)
        self.assertEqual(self.rows(history), events)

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

    def test_duplicate_path_indexes_only_the_final_document(self) -> None:
        first = MappedMemoryDoc("notes/a.md", "firstbody")
        last = MappedMemoryDoc("notes/a.md", "lastbody", {"revision": 2})
        vector = libsql_store.f32_blob(_vector(DIMENSION))
        embedded = []

        def embed(_settings, texts):
            embedded.extend(texts)
            return [_vector(DIMENSION) for _ in texts]

        libsql_store.embed_batch = embed
        for docs, writes in (([first, last], 1), ([last], 0), ([first, last], 0)):
            counts = self.populate(MappedAgent(memory_docs=docs))
            self.assertEqual(counts["memory_docs"], 1)
            self.assertEqual((counts["chunks"], counts["embedded_chunks"]), (writes, writes))
            self.assertEqual(embedded, ["lastbody"])
            self.assertEqual(self.rows(
                "SELECT d.content, json_extract(d.metadata, '$.revision'), "
                "d.indexed_at IS NOT NULL, "
                "c.content, c.embedding FROM memory_documents d JOIN memory_chunks c "
                "ON c.document_id = d.id"
            ), [("lastbody", 2, 1, "lastbody", vector)])
            self.assertEqual(self.rows(
                "SELECT COUNT(*) FROM memory_chunks_fts WHERE memory_chunks_fts MATCH 'firstbody'"
            ), [(0,)])
            self.assertEqual(self.rows(
                "SELECT c.content FROM vector_top_k('idx_memory_chunks_embedding', vector(?), 3) v "
                "JOIN memory_chunks c ON v.id = c._rowid JOIN memory_chunks_fts "
                "ON memory_chunks_fts.rowid = c._rowid WHERE memory_chunks_fts MATCH 'lastbody'",
                (vector,),
            ), [("lastbody",)])

    def test_replay_heals_an_earlier_duplicate_path_with_stale_indexed_text(self) -> None:
        agent = MappedAgent(memory_docs=[MappedMemoryDoc("notes/a.md", "lastbody")])
        self.populate(agent)
        conn = self.connect()
        conn.execute("UPDATE memory_chunks SET content = 'firstbody'")
        conn.commit()
        self.assertEqual(self.populate(agent)["embedded_chunks"], 1)
        self.assertEqual(self.rows(
            "SELECT rowid FROM memory_chunks_fts WHERE memory_chunks_fts MATCH 'firstbody'"
        ), [])
        self.assertEqual(self.rows("SELECT content FROM memory_chunks"), [("lastbody",)])
        self.assertEqual(self.populate(agent)["chunks"], 0)

    def test_ignored_chunk_insert_cannot_stamp_a_document_current(self) -> None:
        conn = self.connect()
        conn.execute(
            "CREATE TRIGGER skip_chunk BEFORE INSERT ON memory_chunks "
            "BEGIN SELECT RAISE(IGNORE); END"
        )
        conn.commit()
        with self.assertRaises(libsql_store.LibSqlStoreError):
            self.populate()
        self.assertEqual(self.rows("SELECT id FROM memory_documents"), [])

    def test_retired_messages_are_deleted(self) -> None:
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
class HistoryTest(_LibSqlTestCase):
    dimension = None

    def test_owner_conflicts_rollback_but_same_owner_can_replay(self) -> None:
        session = HermesSession("s1", "cli", 1, messages=[HermesMessage(1, "user", "first", 1)])
        task = HermesKanbanTask("task", "original")
        snap = HermesAgentSnapshot(
            "/x", markdown_docs={"notes/a.md": "abc"}, sessions=[session],
            kanban=HermesKanbanBoard("/x/kanban.db", tasks=[task]),
        )
        self.populate(map_agent(snap))
        session.messages[0].content = "updated"
        task.title = "replayed"
        self.populate(map_agent(snap))
        events = self.rows("SELECT id, job_id, data FROM job_events")
        self.assertTrue(events)

        session.messages[0].content = "other"
        task.title = "other"
        for sessions in ([session], []):  # Also exercise the job guard independently.
            snap.sessions = sessions
            with self.assertRaises(libsql_store.LibSqlStoreError):
                libsql_store.populate(self.primary, "owner2", map_agent(snap))
            self.assertEqual(self.rows("SELECT user_id FROM memory_documents"), [(OWNER,)])
            self.assertEqual(self.rows("SELECT user_id FROM conversations"), [(OWNER,)])
            self.assertEqual(self.rows("SELECT content FROM conversation_messages"), [("updated",)])
            self.assertEqual(self.rows("SELECT user_id, title FROM agent_jobs"),
                             [(OWNER, "replayed")])
            self.assertEqual(self.rows("SELECT id, job_id, data FROM job_events"), events)

    def test_non_hermes_job_preserves_events_and_rolls_back_other_changes(self) -> None:
        agent = _agent()
        self.populate(agent)
        conn = self.connect()
        conn.execute("UPDATE agent_jobs SET source = 'direct'")
        conn.commit()
        events = self.rows("SELECT id, data FROM job_events")
        agent.memory_docs[0].content = "replacement"
        agent.conversations[0].messages[0].content = "replacement"
        agent.jobs[0].events.clear()
        with self.assertRaises(libsql_store.LibSqlStoreError):
            self.populate(agent)
        self.assertEqual(self.rows("SELECT id, data FROM job_events"), events)
        self.assertEqual(self.rows("SELECT content FROM conversation_messages"), [("hi",)])
        self.assertEqual(self.rows(
            "SELECT COUNT(*) FROM memory_chunks_fts WHERE memory_chunks_fts MATCH 'hello'"
        ), [(1,)])

    def test_rejects_non_hermes_input_job(self) -> None:
        agent = _agent()
        agent.jobs[0].source = "sandbox"
        with self.assertRaises(libsql_store.LibSqlStoreError):
            self.populate(agent)
        self.assertEqual(self.rows("SELECT id FROM agent_jobs"), [])

    def test_cannot_move_inject_or_retire_messages_across_conversations(self) -> None:
        original = _agent().conversations[0]
        original.messages[0].id = message_row_id("s1", 42)
        self.populate(MappedAgent(conversations=[original]))
        other = _agent().conversations[0]
        other.messages[0].id = original.messages[0].id
        other.messages[0].content = "replacement"
        with self.assertRaises(libsql_store.LibSqlStoreError):
            self.populate(MappedAgent(conversations=[other]))
        other.messages[0].conversation_id = original.id
        with self.assertRaises(libsql_store.LibSqlStoreError):
            self.populate(MappedAgent(conversations=[other]))
        other.messages.clear()
        other.retired_message_ids = [42]
        with self.assertRaises(libsql_store.LibSqlStoreError):
            self.populate(MappedAgent(conversations=[other]))
        self.assertEqual(self.rows("SELECT id FROM conversations"), [(original.id,)])
        self.assertEqual(self.rows("SELECT conversation_id, content FROM conversation_messages"),
                         [(original.id, "hi")])

    def _exchange(self) -> HermesAgentSnapshot:
        session = HermesSession("s1", "cli", 1, messages=[
            HermesMessage(1, "user", "question", 1),
            HermesMessage(2, "assistant", None, 1, '[{"function":{}}]'),
            HermesMessage(3, "tool", "remembered", 1, tool_call_id="A"),
            HermesMessage(4, "assistant", "answer", 1),
        ])
        return HermesAgentSnapshot("/x", sessions=[session])

    def _native_question(self, rowid: int) -> None:
        conn = self.connect()
        conn.execute(
            "INSERT INTO conversation_messages "
            "(rowid, id, conversation_id, role, content, created_at) "
            "SELECT ?, ?, conversation_id, 'user', 'native', created_at "
            "FROM conversation_messages LIMIT 1",
            (rowid, f"native-{rowid}"),
        )
        conn.commit()

    def _history(self) -> list:
        return self.rows(
            "SELECT rowid, id, role FROM conversation_messages ORDER BY created_at, rowid"
        )

    def test_tied_repair_reuses_folded_result_slot_before_native_question(self) -> None:
        snap = self._exchange()
        self.populate(map_agent(snap))
        self._native_question(4)
        before = self._history()
        self.assertEqual([row[2] for row in before], ["user", "tool", "assistant", "user"])
        snap.sessions[0].messages[1].tool_calls = '[{"id":"A","name":"memory"}]'
        for _ in range(2):
            self.populate(map_agent(snap))
            self.assertEqual(self._history(), [
                before[0], (before[1][0], message_row_id("s1", 2), "tool_calls"), *before[2:],
            ])
            call = self.rows("SELECT content FROM conversation_messages WHERE role = 'tool_calls'")
            self.assertIn("remembered", call[0][0])

    def test_repair_recovers_previously_displaced_call_at_libsql_precision(self) -> None:
        snap = self._exchange()
        snap.sessions[0].messages[1].tool_calls = '[{"id":"A","name":"memory"}]'
        for msg in snap.sessions[0].messages:
            msg.timestamp += msg.id / 10000  # all four format to the same millisecond
        self.populate(map_agent(snap))
        self._native_question(4)
        before = self._history()
        conn = self.connect()
        conn.execute("UPDATE conversation_messages SET rowid = 5 WHERE role = 'tool_calls'")
        conn.commit()
        self.populate(map_agent(snap))
        self.assertEqual(self._history(), before)

    def test_unrepresentable_tied_repair_rolls_back(self) -> None:
        snap = self._exchange()
        del snap.sessions[0].messages[2]  # No result slot to reclaim.
        self.populate(map_agent(snap))
        self._native_question(0)
        self._native_question(3)
        before = self._history()
        snap.sessions[0].messages[1].tool_calls = '[{"id":"A","name":"memory"}]'
        snap.markdown_docs["notes/a.md"] = "replacement"
        with self.assertRaises(libsql_store.LibSqlStoreError):
            self.populate(map_agent(snap))
        self.assertEqual(self._history(), before)
        self.assertEqual(self.rows("SELECT id FROM memory_documents"), [])

    def test_repair_cannot_reuse_a_rowid_occupied_at_another_timestamp(self) -> None:
        snap = self._exchange()
        del snap.sessions[0].messages[2]
        self.populate(map_agent(snap))
        self._native_question(0)
        self._native_question(3)
        conn = self.connect()
        conn.execute("UPDATE conversation_messages SET created_at = '2026-01-01T00:00:00.000Z' "
                     "WHERE rowid = 0")
        conn.commit()
        before = self._history()
        snap.sessions[0].messages[1].tool_calls = '[{"id":"A","name":"memory"}]'
        with self.assertRaisesRegex(libsql_store.LibSqlStoreError, "rowid"):
            self.populate(map_agent(snap))
        self.assertEqual(self._history(), before)


@unittest.skipUnless(
    libsql_store.driver_available(), "the libsql driver is not installed"
)
class IsolationTest(_LibSqlTestCase):
    """Two owners in one file, read through the runtime's own scoped queries.

    The queries follow ``ic/src/db/libsql/workspace.rs::hybrid_search``:
    full text through ``memory_chunks_fts`` and vector through
    ``vector_top_k('idx_memory_chunks_embedding', …)``, both joined to
    ``memory_documents`` and filtered by ``user_id`` and ``agent_id``. Live
    primary/replica isolation stays a #1318 rehearsal check; this pins the
    writer's half — an import for one owner never becomes another owner's hit.

    Scope checks admit both candidates before filtering by owner. The recall
    check admits only the closest of two distinct vectors, then checks the
    owner's document ID, path and content.
    """

    OTHER_OWNER = "owner2"
    OWNER_VECTOR = [0.1, 0.2, 0.3]
    OTHER_VECTOR = [0.9, 0.8, 0.7]
    OWNER_PATH = "notes/a.md"
    OTHER_PATH = "notes/b.md"
    OWNER_TEXT = "hello world "
    OTHER_TEXT = "hello other "

    def setUp(self) -> None:
        super().setUp()
        self._real_embed = libsql_store.embed_batch
        self.addCleanup(setattr, libsql_store, "embed_batch", self._real_embed)
        libsql_store.embed_batch = lambda _s, texts: [
            list(self.OWNER_VECTOR) for _ in texts
        ]
        self.populate(_agent())
        other = _agent()
        other.memory_docs[0].path = self.OTHER_PATH
        other.memory_docs[0].content = self.OTHER_TEXT * 200
        libsql_store.embed_batch = lambda _s, texts: [
            list(self.OTHER_VECTOR) for _ in texts
        ]
        libsql_store.populate(
            self.primary,
            self.OTHER_OWNER,
            other,
            embeddings=_embeddings(),
            require_indexed_vectors=True,
        )

    def _fts_hits(self, owner: str) -> list[tuple]:
        return self.rows(
            "SELECT d.user_id, d.path FROM memory_chunks_fts fts "
            "JOIN memory_chunks c ON c._rowid = fts.rowid "
            "JOIN memory_documents d ON d.id = c.document_id "
            "WHERE d.user_id = ?1 AND d.agent_id IS ?2 AND memory_chunks_fts MATCH ?3 "
            "ORDER BY rank LIMIT ?4",
            (owner, None, "hello", 10),
        )

    def _vector_hits(
        self, owner: str, query: list[float] | None = None, *, k: int = 10
    ) -> list[tuple]:
        """Scoped ``vector_top_k`` hits as ``(user_id, path, document_id, content)``.

        The projection carries identity and content as well as owner, so a hit
        can be checked for *which* document it is, not only whose it is.
        """
        vector = self.OWNER_VECTOR if query is None else query
        return self.rows(
            "SELECT d.user_id, d.path, d.id, c.content FROM "
            "vector_top_k('idx_memory_chunks_embedding', vector(?1), ?2) AS top_k "
            "JOIN memory_chunks c ON c._rowid = top_k.id "
            "JOIN memory_documents d ON d.id = c.document_id "
            "WHERE d.user_id = ?3 AND d.agent_id IS ?4",
            (json.dumps(vector, separators=(",", ":")), k, owner, None),
        )

    def _document_id(self, owner: str, path: str) -> str:
        (document_id,) = self.rows(
            "SELECT id FROM memory_documents WHERE user_id = ? AND path = ?",
            (owner, path),
        )[0]
        return document_id

    def test_scoped_full_text_search_never_crosses_owners(self) -> None:
        self.assertEqual(self._fts_hits(OWNER), [(OWNER, self.OWNER_PATH)])
        self.assertEqual(
            self._fts_hits(self.OTHER_OWNER), [(self.OTHER_OWNER, self.OTHER_PATH)]
        )
        self.assertEqual(self._fts_hits("owner3"), [])

    def test_scoped_vector_search_never_crosses_owners(self) -> None:
        self.assertEqual(self._vector_hits(OWNER)[0][:2], (OWNER, self.OWNER_PATH))
        self.assertEqual(
            self._vector_hits(self.OTHER_OWNER)[0][:2], (self.OTHER_OWNER, self.OTHER_PATH)
        )
        self.assertEqual(self._vector_hits("owner3"), [])

    def test_owner_scope_holds_across_a_thousand_repeated_queries(self) -> None:
        """Scope is the repeated property; a single read could be luck."""
        for _ in range(1000):
            for owner, path in (
                (OWNER, self.OWNER_PATH),
                (self.OTHER_OWNER, self.OTHER_PATH),
            ):
                hits = self._vector_hits(owner)
                self.assertEqual([hit[:2] for hit in hits], [(owner, path)])

    def test_recall_answers_with_the_owners_own_document_identity(self) -> None:
        """Only the nearest of two distinct vectors reaches the scope filter."""
        for owner, path, text, query, opposite in (
            (OWNER, self.OWNER_PATH, self.OWNER_TEXT, self.OWNER_VECTOR, self.OTHER_VECTOR),
            (
                self.OTHER_OWNER, self.OTHER_PATH, self.OTHER_TEXT,
                self.OTHER_VECTOR, self.OWNER_VECTOR,
            ),
        ):
            with self.subTest(owner=owner):
                self.assertEqual(
                    self._vector_hits(owner, query, k=1),
                    [(owner, path, self._document_id(owner, path), text * 200)],
                )
                self.assertEqual(self._vector_hits(owner, opposite, k=1), [])

    def test_a_foreign_query_vector_still_respects_the_owners_scope(self) -> None:
        """Asking owner1's scope with owner2's vector never reaches owner2's row."""
        hits = self._vector_hits(OWNER, self.OTHER_VECTOR)
        self.assertEqual([hit[:2] for hit in hits], [(OWNER, self.OWNER_PATH)])
        self.assertNotIn(self.OTHER_TEXT.strip(), hits[0][3])

    def test_a_second_owner_import_leaves_the_first_owners_rows_intact(self) -> None:
        self.assertEqual(
            self.rows("SELECT user_id, path FROM memory_documents ORDER BY user_id, path"),
            [(OWNER, self.OWNER_PATH), (OWNER, "notes/empty.md"),
             (self.OTHER_OWNER, self.OTHER_PATH), (self.OTHER_OWNER, "notes/empty.md")],
        )
        self.assertEqual(
            self.rows("SELECT DISTINCT user_id FROM conversations ORDER BY user_id"),
            [(OWNER,), (self.OTHER_OWNER,)],
        )
        self.assertEqual(
            self.rows("SELECT DISTINCT user_id FROM agent_jobs ORDER BY user_id"),
            [(OWNER,), (self.OTHER_OWNER,)],
        )

    def test_a_second_owner_importing_the_same_path_keeps_both_documents(self) -> None:
        """The same path for two owners is two documents, not one overwritten."""
        same = _agent()
        same.memory_docs[0].path = self.OWNER_PATH
        same.memory_docs[0].content = self.OTHER_TEXT * 200
        libsql_store.embed_batch = lambda _s, texts: [
            list(self.OTHER_VECTOR) for _ in texts
        ]
        libsql_store.populate(
            self.primary,
            self.OTHER_OWNER,
            same,
            embeddings=_embeddings(),
            require_indexed_vectors=True,
        )
        self.assertEqual(
            self.rows(
                "SELECT user_id, path, content FROM memory_documents "
                "WHERE path = ? ORDER BY user_id",
                (self.OWNER_PATH,),
            ),
            [
                (OWNER, self.OWNER_PATH, self.OWNER_TEXT * 200),
                (self.OTHER_OWNER, self.OWNER_PATH, self.OTHER_TEXT * 200),
            ],
        )
        # Each owner's scoped read still answers with its own body.
        self.assertTrue(
            self._vector_hits(OWNER, self.OWNER_VECTOR)[0][3].startswith(
                self.OWNER_TEXT.strip()
            )
        )
        self.assertTrue(
            self._vector_hits(self.OTHER_OWNER, self.OTHER_VECTOR)[0][3].startswith(
                self.OTHER_TEXT.strip()
            )
        )

    def test_an_owner_scoped_reimport_cannot_rewrite_another_owners_document(self) -> None:
        before = self.rows(
            "SELECT content FROM memory_documents WHERE user_id = ? AND path = ?",
            (OWNER, self.OWNER_PATH),
        )
        thief = _agent()
        thief.memory_docs[0].path = self.OWNER_PATH
        thief.memory_docs[0].content = "hello stolen " * 200
        libsql_store.embed_batch = lambda _s, texts: [
            list(self.OTHER_VECTOR) for _ in texts
        ]
        libsql_store.populate(
            self.primary,
            self.OTHER_OWNER,
            thief,
            embeddings=_embeddings(),
            require_indexed_vectors=True,
        )
        self.assertEqual(
            self.rows(
                "SELECT content FROM memory_documents WHERE user_id = ? AND path = ?",
                (OWNER, self.OWNER_PATH),
            ),
            before,
        )
        self.assertEqual(self._fts_hits(OWNER), [(OWNER, self.OWNER_PATH)])
        # The owner's own vector read is unchanged too, and still its own body.
        hits = self._vector_hits(OWNER, self.OWNER_VECTOR)
        self.assertEqual(hits[0][:2], (OWNER, self.OWNER_PATH))
        self.assertTrue(hits[0][3].startswith(self.OWNER_TEXT.strip()))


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

    def test_file_copy_matches_the_compared_fields(self) -> None:
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertTrue(report.matches, report.differences)

    def test_same_id_content_change_reports_identifiers_without_memory_text(self) -> None:
        conn = self.connect()
        chunk_id = conn.execute("SELECT id FROM memory_chunks").fetchone()[0]
        conn.execute("UPDATE memory_chunks SET content = 'replacement text' WHERE chunk_index = 0")
        conn.commit()
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertFalse(report.matches)
        details = " ".join(report.differences)
        self.assertIn(chunk_id, details)
        self.assertNotIn("hello world", details)
        self.assertNotIn("replacement text", details)

    def test_message_text_only_change_is_a_difference(self) -> None:
        """A message body change under an unchanged id must not compare equal."""
        conn = self.connect()
        message_id = conn.execute("SELECT id FROM conversation_messages").fetchone()[0]
        conn.execute(
            "UPDATE conversation_messages SET content = 'replacement text' WHERE id = ?",
            (message_id,),
        )
        conn.commit()
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertFalse(report.matches)
        details = " ".join(report.differences)
        self.assertIn("conversation_messages", details)
        self.assertIn(message_id, details)
        self.assertNotIn("replacement text", details)

    def test_settings_value_change_is_a_difference(self) -> None:
        conn = self.connect()
        conn.execute("UPDATE settings SET value = '{\"v\": 2}'")
        conn.commit()
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertFalse(report.matches)
        self.assertIn("settings", " ".join(report.differences))

    def test_equal_counts_do_not_hide_scope_body_vector_or_index_changes(self) -> None:
        for sql, label in (
            ("UPDATE memory_documents SET user_id = 'other'", "memory_documents"),
            ("UPDATE memory_documents SET agent_id = 'agent'", "memory_documents"),
            ("UPDATE memory_documents SET content = 'private body'", "memory_documents"),
            ("UPDATE conversations SET user_id = 'other'", "conversations"),
            ("UPDATE agent_jobs SET user_id = 'other'", "agent_jobs"),
            ("UPDATE job_events SET id = id + 1", "job_events"),
            ("UPDATE memory_chunks SET embedding = NULL", "memory_chunks"),
            ("DROP INDEX idx_memory_chunks_embedding", "idx_memory_chunks_embedding"),
        ):
            with self.subTest(sql=sql):
                copy = self.root / f"{uuid.uuid4()}.db"
                shutil.copy(self.primary, copy)
                conn = self.connect(copy)
                conn.execute(sql)
                conn.commit()
                report = libsql_store.compare_replica(self.primary, copy)
                self.assertFalse(report.matches)
                self.assertIn(label, " ".join(report.differences))
                self.assertNotIn("private body", str(report))

    def test_row_count_difference_is_reported(self) -> None:
        conn = self.connect(self.replica)
        conn.execute("DELETE FROM job_events")
        conn.commit()
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertFalse(report.matches)
        self.assertIn("job_events", report.differences[0])

    def test_missing_table_is_reported_not_raised(self) -> None:
        conn = self.connect(self.replica)
        conn.execute("DROP TABLE settings")
        conn.commit()
        report = libsql_store.compare_replica(self.primary, self.replica)
        self.assertFalse(report.matches)
        self.assertIn("settings", " ".join(report.differences))


if __name__ == "__main__":
    unittest.main()
