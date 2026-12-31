"""Unit tests for loader._populate and loader._insert_secrets.

These cover the SQL generation + transaction shape (mock psycopg2) and the
secret upsert/warning path (mock secrets_ops) without needing root or a live
PostgreSQL. Mirrors the deferred-coverage gap flagged in the v2.0.2.0 review.
"""

from __future__ import annotations

import sys
import types
import unittest
from datetime import datetime, timezone
from unittest import mock

# psycopg2 is a lazy import inside _populate; patching "psycopg2.connect"
# requires the module to be importable. Inject a stub so the tests run
# without the native driver installed.
if "psycopg2" not in sys.modules:
    _stub = types.ModuleType("psycopg2")
    _stub.connect = lambda *a, **k: None  # patched per-test
    _extras = types.ModuleType("psycopg2.extras")
    _extras.Json = lambda obj: obj
    _stub.extras = _extras
    sys.modules["psycopg2"] = _stub
    sys.modules["psycopg2.extras"] = _extras

from hermes_kawarimi.embeddings import EmbeddingSettings
from hermes_kawarimi.loader import ImportResult, _insert_secrets, _populate
from hermes_kawarimi.model import (
    MappedAgent,
    MappedConversation,
    MappedMemoryDoc,
    MappedMessage,
    MappedSecret,
    MappedSetting,
)


def _mapped() -> MappedAgent:
    now = datetime(2024, 1, 1, tzinfo=timezone.utc)
    conv = MappedConversation(
        id="c1",
        channel="cli",
        thread_id="t1",
        started_at=now,
        last_activity=now,
        metadata={"imported_from": "hermes"},
    )
    conv.messages = [
        MappedMessage(
            id="m1", conversation_id="c1", role="user", content="hi", created_at=now
        )
    ]
    return MappedAgent(
        memory_docs=[MappedMemoryDoc(path="SOUL.md", content="x")],
        conversations=[conv],
        secrets=[MappedSecret(name="anthropic_api_key", value="sk-x", provider="anthropic")],
        settings=[MappedSetting(key="hermes.model", value="sonnet")],
    )


class _FakeCursor:
    def __init__(
        self, update_hits: int = 0, documents: list[dict[str, object]] | None = None
    ) -> None:
        self.executed: list[tuple[str, tuple]] = []
        self.rowcount = 0
        # How many memory_documents UPDATEs match an existing row. The old
        # fixture forced every UPDATE to miss, so the UPDATE-hit path (the
        # WI#1251 re-import case) was never exercised.
        self.update_hits = update_hits
        # Optional index-state fixture for the larger re-import tests.
        self.documents = documents

    def _update_document(self, params: tuple) -> None:
        if self.documents is None:
            self.rowcount = 1 if self.update_hits > 0 else 0
            if self.update_hits > 0:
                self.update_hits -= 1
            return

        content, metadata, owner_id, path, candidate_content, candidate_metadata = params
        row = next(
            (
                doc
                for doc in self.documents
                if doc["owner_id"] == owner_id and doc["path"] == path
            ),
            None,
        )
        self.rowcount = 0
        if row is None:
            return
        needs_invalidation = (
            row["indexed_at"] is None
            or (row["content"] != "" and not row["chunks"])
            or row["content"] != candidate_content
            or row["metadata"] != candidate_metadata
        )
        if needs_invalidation:
            row["content"] = content
            row["metadata"] = metadata
            row["indexed_at"] = None
            self.rowcount = 1

    def _insert_document(self, params: tuple) -> None:
        if self.documents is None:
            self.rowcount = 1
            return
        owner_id, path, content, metadata = params
        if any(
            doc["owner_id"] == owner_id and doc["path"] == path
            for doc in self.documents
        ):
            self.rowcount = 0  # ON CONFLICT DO NOTHING for an unchanged row
            return
        self.documents.append(
            {
                "owner_id": owner_id,
                "path": path,
                "content": content,
                "metadata": metadata,
                "indexed_at": None,
                "chunks": [],
            }
        )
        self.rowcount = 1

    def _delete_chunks(self, params: tuple) -> None:
        if self.documents is None:
            self.rowcount = 1
            return
        owner_id, path = params
        for row in self.documents:
            if row["owner_id"] == owner_id and row["path"] == path:
                row["chunks"] = []
                self.rowcount = 1
                return
        self.rowcount = 0

    def execute(self, sql: str, params: tuple) -> None:
        self.executed.append((sql, params))
        normalized = sql.upper()
        if normalized.lstrip().startswith("INSERT INTO MEMORY_CHUNKS"):
            # Chunk insert: `SELECT id ... FROM memory_documents` never
            # yields a row through this fake, but psycopg2 still reports the
            # statement as executed. Counted by _write_chunks, not rowcount.
            self.rowcount = 0
        elif normalized.lstrip().startswith("UPDATE MEMORY_DOCUMENTS"):
            if "INDEXED_AT = NOW()" in normalized:
                # The projection-current stamp _write_chunks issues after
                # replacing a document's chunks. Not a content update.
                self.rowcount = 1
                return
            self._update_document(params)
        elif "INSERT INTO MEMORY_DOCUMENTS" in normalized:
            self._insert_document(params)
        elif "DELETE FROM MEMORY_CHUNKS" in normalized:
            self._delete_chunks(params)
        elif "UPDATE" in normalized:
            self.rowcount = 0
        else:
            self.rowcount = 1

    def fetchone(self) -> tuple[object,] | None:
        return None

    def fetchall(self) -> list[tuple[str, datetime, int]]:
        return []


class _FakeConn:
    def __init__(
        self, update_hits: int = 0, documents: list[dict[str, object]] | None = None
    ) -> None:
        self.autocommit = False
        self.committed = False
        self.rolled_back = False
        self.closed = False
        self._cursor = _FakeCursor(update_hits=update_hits, documents=documents)

    def cursor(self) -> _FakeCursor:
        return self._cursor

    def commit(self) -> None:
        self.committed = True

    def rollback(self) -> None:
        self.rolled_back = True

    def close(self) -> None:
        self.closed = True


class PopulateTest(unittest.TestCase):
    def test_bad_vectors_leave_searchable_chunks_and_commit_without_embeddings(self) -> None:
        settings = EmbeddingSettings(enabled=True, provider="ollama", dimension=2)
        for bad in (None, True, "1", {}, float("nan"), float("inf"), 1e39, 10**500):
            warnings = []
            fake = _FakeConn()
            with (
                self.subTest(component=bad),
                mock.patch("psycopg2.connect", return_value=fake),
                mock.patch("hermes_kawarimi.embeddings._post", return_value={"embeddings": [[bad, 1]]}),
            ):
                counts = _populate("dsn", "owner", _mapped(), embeddings=settings, warnings=warnings)
                self.assertTrue(fake.committed)
                self.assertFalse(fake.rolled_back)
                self.assertEqual(counts["chunks"], 1)
                self.assertEqual(counts["embedded_chunks"], 0)
                vectors = [p[2] for sql, p in fake._cursor.executed if sql.startswith("INSERT INTO memory_chunks")]
                self.assertEqual(vectors, [None])
                self.assertIn("invalid embedding component", warnings[0])

    def test_writes_all_rows_and_commits(self) -> None:
        fake = _FakeConn()
        with mock.patch("psycopg2.connect", return_value=fake):
            counts = _populate("dsn", "owner-1", _mapped())

        self.assertTrue(fake.committed)
        self.assertFalse(fake.rolled_back)
        self.assertTrue(fake.closed)
        self.assertEqual(counts["memory_docs"], 1)
        self.assertEqual(counts["conversations"], 1)
        self.assertEqual(counts["messages"], 1)
        self.assertEqual(counts["settings"], 1)

        sqls = [s.upper() for s, _ in fake._cursor.executed]
        # memory_documents: UPDATE then INSERT (rowcount 0 → INSERT fires)
        self.assertTrue(any("UPDATE MEMORY_DOCUMENTS" in s for s in sqls))
        self.assertTrue(any("INSERT INTO MEMORY_DOCUMENTS" in s for s in sqls))
        # conversations + messages: upserts
        self.assertTrue(any("INSERT INTO CONVERSATIONS" in s and "ON CONFLICT" in s for s in sqls))
        self.assertTrue(
            any("INSERT INTO CONVERSATION_MESSAGES" in s and "ON CONFLICT" in s for s in sqls)
        )
        # settings: upsert
        self.assertTrue(any("INSERT INTO SETTINGS" in s and "ON CONFLICT" in s for s in sqls))

    def test_rollback_on_error(self) -> None:
        fake = _FakeConn()

        def boom(*args: object, **kwargs: object) -> None:
            raise RuntimeError("db down")

        fake._cursor.execute = boom  # type: ignore[assignment]
        with mock.patch("psycopg2.connect", return_value=fake):
            with self.assertRaises(RuntimeError):
                _populate("dsn", "owner-1", _mapped())
        self.assertTrue(fake.rolled_back)
        self.assertFalse(fake.committed)
        self.assertTrue(fake.closed)

    def test_update_hit_skips_insert(self) -> None:
        fake = _FakeConn(update_hits=1)  # UPDATE matched → INSERT must NOT fire

        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", _mapped())

        inserts = [
            s
            for s, _ in fake._cursor.executed
            if "INSERT INTO MEMORY_DOCUMENTS" in s.upper()
        ]
        self.assertEqual(inserts, [])

    def test_update_miss_has_positive_insert_control(self) -> None:
        # BGU-4: the no-INSERT assertion must also have a case where INSERT fires.
        fake = _FakeConn(update_hits=0)
        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", _mapped())

        inserts = [
            s
            for s, _ in fake._cursor.executed
            if "INSERT INTO MEMORY_DOCUMENTS" in s.upper()
        ]
        self.assertEqual(len(inserts), 1)

    # ── WI#1251: an UPDATE-hit must not leave the old search projection ──

    def _memory_doc_statements(
        self, fake: _FakeConn
    ) -> list[tuple[str, tuple]]:
        return [
            (sql, params)
            for sql, params in fake._cursor.executed
            if "memory_documents" in sql.lower()
            or "memory_chunks" in sql.lower()
        ]

    def test_update_hit_invalidates_index_marker(self) -> None:
        fake = _FakeConn(update_hits=1)

        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", _mapped())

        updates = [
            sql
            for sql, _ in self._memory_doc_statements(fake)
            if sql.lstrip().upper().startswith("UPDATE MEMORY_DOCUMENTS")
            # The projection-current stamp _write_chunks issues after writing
            # chunks is not a content invalidation.
            and "INDEXED_AT = NOW()" not in sql.upper()
        ]
        self.assertEqual(len(updates), 1)
        normalized = " ".join(updates[0].upper().split())
        self.assertIn("INDEXED_AT = NULL", normalized)

    def test_update_hit_retires_chunks_for_same_document(self) -> None:
        fake = _FakeConn(update_hits=1)

        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", _mapped())

        deletes = [
            (sql, params)
            for sql, params in self._memory_doc_statements(fake)
            if sql.lstrip().upper().startswith("DELETE FROM MEMORY_CHUNKS")
        ]
        self.assertEqual(len(deletes), 1, "UPDATE-hit must retire the old chunks")
        sql, params = deletes[0]
        self.assertIn("document_id", sql.lower())
        # Scoped to the imported document only: never a blanket chunk purge.
        self.assertEqual(params, ("owner-1", "SOUL.md"))

    def test_update_miss_does_not_touch_chunks(self) -> None:
        fake = _FakeConn(update_hits=0)

        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", _mapped())

        deletes = [
            sql
            for sql, _ in self._memory_doc_statements(fake)
            if sql.lstrip().upper().startswith("DELETE FROM MEMORY_CHUNKS")
        ]
        self.assertEqual(deletes, [], "a freshly inserted document owns no chunks")

    def test_update_hit_rollback_discards_marker_and_chunks(self) -> None:
        fake = _FakeConn(update_hits=1)
        calls = {"n": 0}
        original = fake._cursor.execute

        def fail_on_chunk_delete(sql: str, params: tuple) -> None:
            calls["n"] += 1
            original(sql, params)
            if sql.lstrip().upper().startswith("DELETE FROM MEMORY_CHUNKS"):
                raise RuntimeError("chunk delete failed")

        fake._cursor.execute = fail_on_chunk_delete  # type: ignore[assignment]
        with mock.patch("psycopg2.connect", return_value=fake):
            with self.assertRaises(RuntimeError):
                _populate("dsn", "owner-1", _mapped())

        # Content, marker and chunk retirement share one transaction, so a
        # failure rolls all three back together (no half-applied import).
        self.assertTrue(fake.rolled_back)
        self.assertFalse(fake.committed)
        self.assertTrue(fake.closed)
        self.assertGreater(calls["n"], 0)

    @staticmethod
    def _many_docs() -> MappedAgent:
        return MappedAgent(
            memory_docs=[
                MappedMemoryDoc(path=f"memories/{i}.md", content=f"body {i}")
                for i in range(151)
            ]
        )

    @staticmethod
    def _many_rows(source: MappedAgent) -> list[dict[str, object]]:
        return [
            {
                "owner_id": "owner-1",
                "path": doc.path,
                "content": doc.content,
                "metadata": {"kawarimi_index_version": 1},
                "indexed_at": "2024-01-01",
                "chunks": [f"chunk {doc.path}"],
            }
            for doc in source.memory_docs
        ]

    def test_151_identical_versioned_imports_keep_current_chunks(self) -> None:
        source = self._many_docs()
        rows = self._many_rows(source)
        fake = _FakeConn(documents=rows)
        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", source)

        # Every one of these rows retains its valid projection. None enters a
        # repair queue, so the 100-row boot cap and heartbeat setting are moot.
        self.assertEqual(len(rows), 151)
        self.assertTrue(all(row["indexed_at"] is not None for row in rows))
        self.assertTrue(all(row["chunks"] for row in rows))
        updates = [
            sql
            for sql, _ in fake._cursor.executed
            if sql.upper().startswith("UPDATE MEMORY_DOCUMENTS")
        ]
        self.assertEqual(len(updates), 151)
        self.assertTrue(all("metadata IS DISTINCT FROM" in sql for sql in updates))
        self.assertFalse(any(sql.startswith("DELETE FROM memory_chunks") for sql, _ in fake._cursor.executed))

    def test_unversioned_and_stale_identical_rows_still_invalidate(self) -> None:
        source = self._many_docs()
        rows = self._many_rows(source)
        # A pre-version import can have matching body + stamped old chunks.
        rows[0]["metadata"] = {}
        # A pre-version already-stale row must retire its old chunks, not be
        # mistaken for a current one merely because its body matches.
        rows[1]["metadata"] = {}
        rows[1]["indexed_at"] = None
        rows[2]["indexed_at"] = None  # versioned + already stale + equal body
        rows[3]["chunks"] = []  # stamped, but projection is missing
        fake = _FakeConn(documents=rows)
        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", source)

        self.assertIsNone(rows[0]["indexed_at"])
        self.assertEqual(rows[0]["chunks"], [])
        self.assertEqual(rows[0]["metadata"]["kawarimi_index_version"], 1)
        self.assertIsNone(rows[1]["indexed_at"])
        self.assertEqual(rows[1]["chunks"], [])
        self.assertEqual(rows[1]["metadata"]["kawarimi_index_version"], 1)
        self.assertIsNone(rows[2]["indexed_at"])
        self.assertEqual(rows[2]["chunks"], [])
        self.assertIsNone(rows[3]["indexed_at"])
        self.assertTrue(all(row["indexed_at"] is not None for row in rows[4:]))
        self.assertTrue(all(row["chunks"] for row in rows[4:]))

    def test_151_changed_imports_all_enter_repair_queue(self) -> None:
        source = self._many_docs()
        rows = self._many_rows(source)
        for row in rows:
            row["content"] = f"old {row['content']}"
        fake = _FakeConn(documents=rows)
        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", source)

        self.assertEqual(len(rows), 151)
        self.assertTrue(all(row["indexed_at"] is None for row in rows))
        self.assertTrue(all(row["chunks"] == [] for row in rows))
        # This is the input to the boot follow-up: it must drain every pending
        # row in bounded 100-row batches, without enabling the heartbeat.
        self.assertEqual(sum(row["indexed_at"] is None for row in rows), 151)


class RetireFoldedRowsTest(unittest.TestCase):
    """WI#1263: rows an earlier import wrote for folded source messages go."""

    def _conv_with_retired(self) -> MappedConversation:
        conv = MappedConversation(
            id="c1",
            channel="cli",
            thread_id="t1",
            started_at=datetime(2024, 1, 1, tzinfo=timezone.utc),
            last_activity=datetime(2024, 1, 1, tzinfo=timezone.utc),
            metadata={"imported_from": "hermes", "hermes_session_id": "sess-1"},
        )
        conv.messages = [
            MappedMessage(
                id="m1", conversation_id="c1", role="user", content="hi", created_at=datetime(2024, 1, 1, tzinfo=timezone.utc)
            )
        ]
        conv.retired_message_ids = [3, 4]
        return conv

    def _mapped_with_retired(self) -> MappedAgent:
        mapped = _mapped()
        mapped.conversations = [self._conv_with_retired()]
        return mapped

    def test_retired_rows_are_deleted_for_this_conversation_only(self) -> None:
        fake = _FakeConn()
        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", self._mapped_with_retired())

        deletes = [
            (sql, params)
            for sql, params in fake._cursor.executed
            if sql.lstrip().upper().startswith("DELETE FROM CONVERSATION_MESSAGES")
        ]
        self.assertEqual(len(deletes), 1)
        sql, params = deletes[0]
        self.assertIn("conversation_id", sql.lower())
        self.assertEqual(params[0], "c1")
        # Ids are derived by the mapper, so an earlier import's rows are hit.
        from hermes_kawarimi.mapper import message_row_id

        self.assertEqual(
            params[1],
            [message_row_id("sess-1", 3), message_row_id("sess-1", 4)],
        )

    def test_conversation_without_folded_rows_deletes_nothing(self) -> None:
        fake = _FakeConn()
        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", _mapped())

        deletes = [
            sql
            for sql, _ in fake._cursor.executed
            if sql.lstrip().upper().startswith("DELETE FROM CONVERSATION_MESSAGES")
        ]
        self.assertEqual(deletes, [])

    def test_malformed_call_preserves_output_until_repaired(self) -> None:
        from hermes_kawarimi.mapper import map_agent, message_row_id
        from hermes_kawarimi.model import HermesAgentSnapshot, HermesMessage, HermesSession

        session = HermesSession(id="sess-1", source="cli", started_at=1)
        session.messages = [
            HermesMessage(1, "user", "question", 1),
            HermesMessage(2, "assistant", None, 2, "malformed-private-arguments"),
            HermesMessage(3, "tool", "recoverable-output", 3, tool_call_id="A"),
            HermesMessage(4, "assistant", "done", 4),
        ]
        snap = HermesAgentSnapshot(source_path="/x", sessions=[session])
        # Reconstruct the four deterministic rows written by the old mapper.
        ids = [message_row_id(session.id, msg.id) for msg in session.messages]
        stored = {
            key: (msg.role, msg.content or msg.tool_calls or "")
            for key, msg in zip(ids, session.messages)
        }

        def reimport() -> list[str]:
            mapped = map_agent(snap)
            fake = _FakeConn()
            with mock.patch("psycopg2.connect", return_value=fake):
                _populate("dsn", "owner-1", mapped)
            deleted = []
            for sql, params in fake._cursor.executed:
                if sql.startswith("INSERT INTO conversation_messages"):
                    stored[params[0]] = (params[2], params[3])
                if sql.startswith("DELETE FROM conversation_messages"):
                    self.assertEqual(params[0], mapped.conversations[0].id)
                    deleted.extend(params[1])
                    for key in params[1]:
                        stored.pop(key, None)
            return deleted

        for _ in range(2):
            self.assertEqual(reimport(), [ids[1]])
            self.assertEqual(list(stored.values()), [
                ("user", "question"), ("tool", "recoverable-output"), ("assistant", "done"),
            ])
        session.messages[2].content = ""
        self.assertEqual(reimport(), [ids[1]])
        self.assertEqual(stored[ids[2]], ("tool", "recoverable-output"))
        session.messages[1].tool_calls = '[{"id":"A","name":"memory"}]'
        session.messages[2].content = "recoverable-output"
        self.assertEqual(reimport(), [ids[2]])
        self.assertEqual(stored[ids[1]][0], "tool_calls")
        self.assertIn("recoverable-output", stored[ids[1]][1])
        self.assertNotIn(ids[2], stored)

    def test_missing_session_id_retires_nothing(self) -> None:
        conv = self._conv_with_retired()
        conv.metadata = {"imported_from": "hermes"}
        mapped = _mapped()
        mapped.conversations = [conv]
        fake = _FakeConn()
        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", mapped)

        deletes = [
            sql
            for sql, _ in fake._cursor.executed
            if sql.lstrip().upper().startswith("DELETE FROM CONVERSATION_MESSAGES")
        ]
        self.assertEqual(deletes, [])

    def _tied_exchange(self) -> MappedConversation:
        conv = self._conv_with_retired()
        conv.messages.extend([
            MappedMessage("call", conv.id, "tool_calls", "[]", conv.started_at),
            MappedMessage("answer", conv.id, "assistant", "final", conv.started_at),
        ])
        conv.retired_message_ids = []
        return conv

    def _write_tied(
        self, fake: _FakeConn, conv: MappedConversation, stored: dict[str, int]
    ) -> dict[str, int]:
        existing = [(key, conv.started_at, order) for key, order in stored.items()]
        # Simulate the identity allocated by INSERT and preserved on conflict.
        last = max(stored.values(), default=0)
        assigned = [(stored.get(msg.id, last + i),) for i, msg in enumerate(conv.messages, 1)]
        with (
            mock.patch("psycopg2.connect", return_value=fake),
            mock.patch.object(fake._cursor, "fetchall", return_value=existing),
            mock.patch.object(fake._cursor, "fetchone", side_effect=assigned),
        ):
            _populate("dsn", "owner-1", MappedAgent(conversations=[conv]))
        statements = fake._cursor.executed
        sql, params = next((s, p) for s, p in statements if s.startswith("SELECT id::text"))
        self.assertIn("WHERE conversation_id = %s AND created_at = ANY", sql)
        self.assertIn("FOR UPDATE", sql)
        self.assertEqual(params, (conv.id, [conv.started_at]))
        first_write = next(
            i for i, (s, _) in enumerate(statements)
            if s.startswith("INSERT INTO conversation_messages")
        )
        self.assertLess(statements.index((sql, params)), first_write)
        return {p[0]: p[-1] for s, p in statements if "OVERRIDING SYSTEM VALUE" in s}

    def test_repair_reuses_only_displaced_imported_slots_at_the_same_time(self) -> None:
        from hermes_kawarimi.mapper import message_row_id

        conv = self._tied_exchange()
        conv.retired_message_ids = [3]
        result = message_row_id("sess-1", 3)
        cases = [
            # A previously omitted call takes the slot of its result.
            (["m1", result, "answer", "native"], {"call": 2}),
            # An earlier repair already consumed the result but inverted the rows.
            (["m1", "answer", "call"], {"call": 2, "answer": 3}),
            # A repeated import leaves existing tie-breakers alone.
            (["m1", "call", "answer"], {}),
        ]
        for stored, moves in cases:
            with self.subTest(stored=stored):
                fake = _FakeConn()
                prior = {key: n for n, key in enumerate(stored, 1)}
                self.assertEqual(self._write_tied(fake, conv, prior), moves)
                self.assertEqual([
                    p for s, p in fake._cursor.executed if s.startswith("DELETE FROM conversation_messages")
                ], [(conv.id, [result, *moves])])

    def test_growing_exchange_uses_only_space_between_native_messages(self) -> None:
        cases = [
            ({"m1": 1, "answer": 2, "next": 3}, {"m1": 0, "call": 1}),
            ({"m1": 10, "answer": 30, "next": 40}, {"call": 11}),
            ({"prev": 1, "m1": 2, "answer": 3, "next": 5}, {"call": 3, "answer": 4}),
            ({"m1": 0, "call": 1, "answer": 2, "next": 3}, {}),
            # The previous loader already put the imported answer on the native question.
            ({"m1": 1, "call": 2, "next": 3, "answer": 5}, {"m1": 0, "call": 1, "answer": 2}),
        ]
        for stored, moves in cases:
            with self.subTest(stored=stored):
                fake = _FakeConn()
                self.assertEqual(self._write_tied(fake, self._tied_exchange(), stored), moves)
                self.assertTrue(fake.committed)
                for sql, params in fake._cursor.executed:
                    if sql.startswith("DELETE FROM conversation_messages"):
                        self.assertEqual(set(params[1]), set(moves))

    def test_two_exchanges_grow_on_opposite_sides_of_a_native_message(self) -> None:
        conv = self._tied_exchange()
        conv.messages.extend([
            MappedMessage("m2", conv.id, "user", "second", conv.started_at),
            MappedMessage("call2", conv.id, "tool_calls", "[]", conv.started_at),
            MappedMessage("answer2", conv.id, "assistant", "done", conv.started_at),
        ])
        stored = {"m1": 10, "answer": 11, "native": 12, "m2": 14, "answer2": 18, "next": 21}
        moves = self._write_tied(_FakeConn(), conv, stored)
        self.assertEqual(moves, {"m1": 9, "call": 10, "call2": 15})

    def test_no_space_between_native_messages_rolls_back_repair(self) -> None:
        fake = _FakeConn()
        stored = {"prev": 9, "m1": 10, "answer": 11, "next": 12}
        with self.assertRaisesRegex(RuntimeError, "no room without crossing a native message"):
            self._write_tied(fake, self._tied_exchange(), stored)
        self.assertTrue(fake.rolled_back)
        self.assertFalse(fake.committed)
        self.assertFalse(any(sql.startswith("DELETE") for sql, _ in fake._cursor.executed))

    def test_reversing_existing_rows_across_a_native_message_fails_closed(self) -> None:
        fake = _FakeConn()
        stored = {"answer": 1, "native": 2, "m1": 3}
        with self.assertRaisesRegex(RuntimeError, "across a native message"):
            self._write_tied(fake, self._tied_exchange(), stored)
        self.assertTrue(fake.rolled_back)
        self.assertFalse(fake.committed)

    def test_incomplete_tied_rows_roll_back_before_retiring_results(self) -> None:
        conv = self._conv_with_retired()
        conv.messages.append(MappedMessage("call", conv.id, "tool_calls", "[]", conv.started_at))
        fake = _FakeConn()  # The upsert failed to return a write_order.
        with mock.patch("psycopg2.connect", return_value=fake):
            with self.assertRaisesRegex(RuntimeError, "incomplete imported message ordering"):
                _populate("dsn", "owner-1", MappedAgent(conversations=[conv]))
        self.assertTrue(fake.rolled_back)
        self.assertFalse(fake.committed)
        self.assertFalse(any(sql.startswith("DELETE") for sql, _ in fake._cursor.executed))

    def test_plain_tied_messages_keep_their_existing_order(self) -> None:
        conv = self._conv_with_retired()
        conv.retired_message_ids = []
        conv.messages.append(MappedMessage("answer", conv.id, "assistant", "final", conv.started_at))
        fake = _FakeConn()
        with mock.patch("psycopg2.connect", return_value=fake):
            _populate("dsn", "owner-1", MappedAgent(conversations=[conv]))
        self.assertFalse(any("write_order" in sql for sql, _ in fake._cursor.executed))

    def test_reimported_kanban_card_never_lands_in_an_active_state(self) -> None:
        from hermes_kawarimi.kanban import HermesKanbanBoard, HermesKanbanTask
        from hermes_kawarimi.mapper import map_agent
        from hermes_kawarimi.model import HermesAgentSnapshot

        board = HermesKanbanBoard(source_path="/x/kanban.db")
        card = HermesKanbanTask(id="t-1", title="Ship it", status="done")
        board.tasks.append(card)
        snap = HermesAgentSnapshot(source_path="/x", kanban=board)

        def job_rows(mapped: MappedAgent) -> list[tuple]:
            fake = _FakeConn()
            with mock.patch("psycopg2.connect", return_value=fake):
                _populate("dsn", "owner-1", mapped)
            return [
                params
                for sql, params in fake._cursor.executed
                if sql.startswith("INSERT INTO agent_jobs")
            ]

        first = job_rows(map_agent(snap))
        self.assertEqual(first[0][4], "completed")
        self.assertEqual(first[0][5], "hermes")

        # A repeat import of the same card in an unknown status updates the
        # existing row to a terminal state instead of leaving a live job.
        card.status = "shipped"
        mapped = map_agent(snap)
        second = job_rows(mapped)
        self.assertEqual(second[0][0], first[0][0], "deterministic id is reused")
        self.assertEqual(second[0][4], "failed")
        self.assertTrue(any("unknown status" in w for w in mapped.warnings), mapped.warnings)


class InsertSecretsTest(unittest.TestCase):
    def test_inserts_each_secret_and_counts(self) -> None:
        result = ImportResult()
        with mock.patch(
            "hermes_kawarimi.loader.secrets_ops.insert_secret"
        ) as mocked:
            _insert_secrets("dsn", "key", "owner-1", _mapped(), result)
        self.assertEqual(result.counts["secrets"], 1)
        self.assertEqual(mocked.call_count, 1)
        mocked.assert_called_once_with(
            "dsn", "key", "owner-1", "anthropic_api_key", "sk-x"
        )

    def test_failure_appends_warning_not_error(self) -> None:
        result = ImportResult()
        with mock.patch(
            "hermes_kawarimi.loader.secrets_ops.insert_secret",
            side_effect=RuntimeError("encrypt failed"),
        ):
            _insert_secrets("dsn", "key", "owner-1", _mapped(), result)
        self.assertEqual(result.counts.get("secrets"), 0)
        self.assertTrue(
            any("anthropic_api_key" in w and "encrypt failed" in w for w in result.warnings)
        )
        # populate-level error stays None — per-secret failures are warnings
        self.assertIsNone(result.error)


if __name__ == "__main__":
    unittest.main()
