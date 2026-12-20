"""Tests for reading Hermes memory-provider stores.

Two properties carry the weight here: the readers must never execute what the
source home contains, and a store that exists but cannot be read must be
reported rather than silently treated as empty.
"""

from __future__ import annotations

import json
import os
import pickle
import sqlite3
import tempfile
import unittest
import uuid
from pathlib import Path

from hermes_kawarimi.memory_providers import (
    UnsafePickleError,
    read_enfold,
    read_mem0,
    read_pickle_safely,
    read_providers,
)


class _Exploding:
    """A pickle payload whose load would run a command."""

    def __reduce__(self):
        return (os.system, ("echo should-never-run",))


def _write_qdrant(root: Path, collection: str, points: list[tuple[str, bytes]]) -> None:
    db = root / "collection" / collection / "storage.sqlite"
    db.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(db)
    try:
        conn.execute("CREATE TABLE points (id TEXT PRIMARY KEY, point BLOB)")
        conn.executemany("INSERT INTO points (id, point) VALUES (?, ?)", points)
        conn.commit()
    finally:
        conn.close()


def _point(point_id: str, data: str, **payload: object) -> bytes:
    return pickle.dumps(
        {
            "__class__": "qdrant_client.http.models.models.PointStruct",
            "id": point_id,
            "vector": {"": [0.1, 0.2]},
            "payload": {"data": data, **payload},
        }
    )


def _write_enfold(db: Path, rows: list[dict]) -> None:
    conn = sqlite3.connect(db)
    try:
        conn.execute(
            """
            CREATE TABLE facts (
                fact_id INTEGER PRIMARY KEY AUTOINCREMENT,
                content TEXT NOT NULL,
                category TEXT DEFAULT 'general',
                tags TEXT DEFAULT '',
                trust_score REAL DEFAULT 0.5,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                hrr_vector BLOB,
                valid_from TIMESTAMP,
                invalid_at TIMESTAMP,
                superseded_by INTEGER
            )
            """
        )
        for row in rows:
            columns = ", ".join(row)
            marks = ", ".join("?" for _ in row)
            conn.execute(f"INSERT INTO facts ({columns}) VALUES ({marks})", tuple(row.values()))
        conn.commit()
    finally:
        conn.close()


class PickleSafetyTest(unittest.TestCase):
    def test_reduce_is_refused(self) -> None:
        with self.assertRaises(UnsafePickleError) as ctx:
            read_pickle_safely(pickle.dumps(_Exploding()))
        self.assertIn("REDUCE", str(ctx.exception))

    def test_global_records_the_class_without_importing_it(self) -> None:
        # A bare GLOBAL opcode names a class as *data*: it must never be
        # imported or called, so the stream decodes to a marker dict.
        self.assertEqual(
            read_pickle_safely(b"\x80\x04cos\nsystem\n."),
            {"__class__": "os.system"},
        )

    def test_reduce_after_a_global_is_refused(self) -> None:
        # GLOBAL alone is inert; the call only happens at REDUCE, which stays
        # off the allowlist.
        payload = b"\x80\x04cbuiltins\neval\nX\x01\x00\x00\x001R."
        with self.assertRaises(UnsafePickleError) as ctx:
            read_pickle_safely(payload)
        self.assertIn("REDUCE", str(ctx.exception))

    def test_instance_opcodes_are_refused(self) -> None:
        for payload in (b"\x80\x04cbuiltins\nobject\n).", b"\x80\x04(cos\nsystem\no."):
            with self.assertRaises(UnsafePickleError):
                read_pickle_safely(payload)

    def test_containers_and_scalars_round_trip(self) -> None:
        value = {"a": [1, 2.5, "three"], "b": {"c": (1, 2)}, "d": True, "e": None}
        self.assertEqual(read_pickle_safely(pickle.dumps(value)), value)

    def test_oversized_pickle_is_refused(self) -> None:
        with self.assertRaises(UnsafePickleError):
            read_pickle_safely(b"\x80\x04" + b"x" * (64 * 1024 * 1024 + 1))

    def test_truncated_stream_is_refused(self) -> None:
        with self.assertRaises(UnsafePickleError):
            read_pickle_safely(pickle.dumps({"a": 1, "b": 2})[:-3])


class Mem0Test(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.home = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _write_config(self, **overrides: object) -> None:
        config = {
            "mode": "oss",
            "oss": {"vector_store": {"provider": "qdrant", "config": {"path": "mem0_qdrant"}}},
        }
        config.update(overrides)
        (self.home / "mem0.json").write_text(json.dumps(config), encoding="utf-8")

    def test_no_config_means_no_store(self) -> None:
        self.assertIsNone(read_mem0(self.home))

    def test_reads_facts_from_the_local_collection(self) -> None:
        self._write_config()
        _write_qdrant(
            self.home / "mem0_qdrant",
            "mem0",
            [
                (
                    "row-1",
                    _point(
                        "point-1",
                        "Volta fixed the embedder",
                        user_id="openjaw",
                        agent_id="hermes",
                        created_at="2026-07-20T12:26:30+00:00",
                    ),
                )
            ],
        )

        store = read_mem0(self.home)
        self.assertIsNotNone(store)
        self.assertEqual(store.count, 1)
        fact = store.facts[0]
        self.assertEqual(fact.source_id, "point-1")
        self.assertEqual(fact.content, "Volta fixed the embedder")
        self.assertEqual(fact.created_at, "2026-07-20T12:26:30+00:00")
        self.assertEqual(fact.attributes["user_id"], "openjaw")
        self.assertEqual(fact.attributes["collection"], "mem0")

    def test_hostile_point_is_skipped_and_counted(self) -> None:
        self._write_config()
        _write_qdrant(
            self.home / "mem0_qdrant",
            "mem0",
            [
                ("row-1", _point("point-1", "safe fact")),
                ("row-2", pickle.dumps(_Exploding())),
            ],
        )

        store = read_mem0(self.home)
        self.assertEqual(store.count, 1)
        self.assertEqual(store.facts[0].content, "safe fact")
        self.assertTrue(any("could not be decoded safely" in w for w in store.warnings))

    def test_points_without_text_are_skipped(self) -> None:
        self._write_config()
        _write_qdrant(
            self.home / "mem0_qdrant",
            "mem0",
            [("row-1", pickle.dumps({"id": "p", "payload": {"user_id": "x"}}))],
        )
        store = read_mem0(self.home)
        self.assertEqual(store.count, 0)
        self.assertEqual(store.warnings, [])

    def test_platform_mode_is_reported_not_imported(self) -> None:
        self._write_config(mode="platform")
        store = read_mem0(self.home)
        self.assertEqual(store.count, 0)
        self.assertTrue(any("behind an API" in w for w in store.warnings))

    def test_non_qdrant_vector_store_is_reported(self) -> None:
        self._write_config(
            oss={"vector_store": {"provider": "chroma", "config": {"path": "x"}}}
        )
        store = read_mem0(self.home)
        self.assertEqual(store.count, 0)
        self.assertTrue(any("not a local Qdrant" in w for w in store.warnings))

    def test_missing_collection_is_reported(self) -> None:
        self._write_config()
        (self.home / "mem0_qdrant").mkdir()
        store = read_mem0(self.home)
        self.assertEqual(store.count, 0)
        self.assertTrue(any("no Qdrant collections" in w for w in store.warnings))

    def test_source_is_never_written(self) -> None:
        self._write_config()
        _write_qdrant(self.home / "mem0_qdrant", "mem0", [("row-1", _point("p", "fact"))])
        db = self.home / "mem0_qdrant" / "collection" / "mem0" / "storage.sqlite"
        before = db.read_bytes()

        read_mem0(self.home)
        self.assertEqual(db.read_bytes(), before)


class EnfoldTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.home = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_no_database_means_no_store(self) -> None:
        self.assertIsNone(read_enfold(self.home))

    def test_reads_current_facts_only(self) -> None:
        _write_enfold(
            self.home / "memory_store.db",
            [
                {"fact_id": 1, "content": "current fact", "category": "general", "tags": "a,b"},
                {"fact_id": 2, "content": "invalidated", "invalid_at": "2026-01-01"},
                {"fact_id": 3, "content": "superseded", "superseded_by": 1},
            ],
        )

        store = read_enfold(self.home)
        self.assertEqual(store.count, 1)
        fact = store.facts[0]
        self.assertEqual(fact.content, "current fact")
        self.assertEqual(fact.category, "general")
        self.assertEqual(fact.tags, ["a", "b"])
        self.assertEqual(fact.source_id, "1")

    def test_hrr_vector_is_not_carried(self) -> None:
        _write_enfold(
            self.home / "memory_store.db",
            [{"fact_id": 1, "content": "fact", "hrr_vector": b"\x00\x01"}],
        )
        store = read_enfold(self.home)
        self.assertNotIn("hrr_vector", store.facts[0].attributes)

    def test_database_without_facts_table_is_reported(self) -> None:
        conn = sqlite3.connect(self.home / "memory_store.db")
        conn.execute("CREATE TABLE other (id INTEGER)")
        conn.commit()
        conn.close()

        store = read_enfold(self.home)
        self.assertEqual(store.count, 0)
        self.assertTrue(any("no facts table" in w for w in store.warnings))

    def test_plugin_db_path_overrides_the_default(self) -> None:
        custom = self.home / "custom" / "store.db"
        custom.parent.mkdir()
        _write_enfold(custom, [{"fact_id": 1, "content": "from custom path"}])

        store = read_enfold(self.home, {"plugins": {"enfold": {"db_path": str(custom)}}})
        self.assertEqual(store.count, 1)
        self.assertEqual(store.facts[0].content, "from custom path")

    def test_blank_content_is_skipped(self) -> None:
        _write_enfold(
            self.home / "memory_store.db",
            [{"fact_id": 1, "content": "   "}, {"fact_id": 2, "content": "real"}],
        )
        self.assertEqual(read_enfold(self.home).count, 1)


class ReadProvidersTest(unittest.TestCase):
    def test_absent_stores_yield_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(read_providers(Path(tmp)), [])

    def test_both_providers_are_returned_when_present(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            (home / "mem0.json").write_text(
                json.dumps({"mode": "oss", "oss": {"vector_store": {"provider": "qdrant"}}}),
                encoding="utf-8",
            )
            _write_qdrant(home / "mem0_qdrant", "mem0", [("r", _point("p", "mem0 fact"))])
            _write_enfold(home / "memory_store.db", [{"fact_id": 1, "content": "enfold fact"}])

            stores = {s.provider: s for s in read_providers(home)}
            self.assertEqual(stores["mem0"].count, 1)
            self.assertEqual(stores["enfold"].count, 1)


class PathConfinementTest(unittest.TestCase):
    """A provider path must never resolve outside the Hermes home."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.outside = self.root / "outside"
        self.outside.mkdir()
        (self.outside / "secret.db").write_text("not yours", encoding="utf-8")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _mem0_config(self, path: str) -> None:
        (self.home / "mem0.json").write_text(
            json.dumps(
                {
                    "mode": "oss",
                    "oss": {"vector_store": {"provider": "qdrant", "config": {"path": path}}},
                }
            ),
            encoding="utf-8",
        )

    def test_absolute_path_outside_home_is_refused(self) -> None:
        self._mem0_config(str(self.outside))
        store = read_mem0(self.home)
        self.assertEqual(store.facts, [])
        self.assertTrue(any("refused" in w for w in store.warnings))

    def test_relative_escape_is_refused(self) -> None:
        self._mem0_config("../outside")
        store = read_mem0(self.home)
        self.assertEqual(store.facts, [])
        self.assertTrue(any("refused" in w for w in store.warnings))

    def test_tilde_resolves_inside_the_home_not_root_home(self) -> None:
        self._mem0_config("~/mem0_qdrant")
        store = read_mem0(self.home)
        self.assertEqual(store.source_path, str((self.home / "mem0_qdrant").resolve()))

    def test_symlink_escape_is_refused(self) -> None:
        (self.home / "escape").symlink_to(self.outside, target_is_directory=True)
        self._mem0_config("escape")
        store = read_mem0(self.home)
        self.assertEqual(store.facts, [])
        self.assertTrue(any("refused" in w for w in store.warnings))

    def test_enfold_plugin_db_path_outside_home_is_refused(self) -> None:
        store = read_enfold(
            self.home, {"plugins": {"memory": {"db_path": str(self.outside / "secret.db")}}}
        )
        self.assertEqual(store.facts, [])
        self.assertTrue(any("refused" in w for w in store.warnings))

    def test_enfold_default_path_is_unaffected(self) -> None:
        self.assertIsNone(read_enfold(self.home, {"plugins": {}}))

    def test_uri_path_with_query_characters_opens_the_intended_file(self) -> None:
        # An unencoded '?' would make SQLite read the query, not the path.
        odd = self.home / "weird?name.db"
        _write_enfold(odd, [{"fact_id": 1, "content": "odd path fact"}])
        store = read_enfold(self.home, {"plugins": {"m": {"db_path": "weird?name.db"}}})
        self.assertEqual(store.count, 1)
        self.assertEqual(store.facts[0].content, "odd path fact")


class EnfoldColumnTest(unittest.TestCase):
    """Filters must follow the columns the store actually has."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.home = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _write(self, columns: list[str], rows: list[tuple]) -> None:
        db = self.home / "memory_store.db"
        conn = sqlite3.connect(db)
        try:
            conn.execute(f"CREATE TABLE facts ({', '.join(columns)})")
            marks = ", ".join("?" for _ in rows[0])
            conn.executemany(f"INSERT INTO facts VALUES ({marks})", rows)
            conn.commit()
        finally:
            conn.close()

    def test_superseded_only_store_is_filtered(self) -> None:
        self._write(
            ["fact_id INTEGER PRIMARY KEY", "content TEXT", "superseded_by INTEGER"],
            [(1, "current", None), (2, "retracted", 1)],
        )
        store = read_enfold(self.home)
        self.assertEqual([f.content for f in store.facts], ["current"])

    def test_invalid_only_store_is_filtered(self) -> None:
        self._write(
            ["fact_id INTEGER PRIMARY KEY", "content TEXT", "invalid_at TIMESTAMP"],
            [(1, "current", None), (2, "retracted", "2026-01-01")],
        )
        store = read_enfold(self.home)
        self.assertEqual([f.content for f in store.facts], ["current"])

    def test_store_without_either_column_reads_everything(self) -> None:
        self._write(["fact_id INTEGER PRIMARY KEY", "content TEXT"], [(1, "a"), (2, "b")])
        store = read_enfold(self.home)
        self.assertEqual([f.content for f in store.facts], ["a", "b"])

    def test_store_without_fact_id_does_not_fail(self) -> None:
        self._write(["content TEXT"], [("a",), ("b",)])
        store = read_enfold(self.home)
        self.assertEqual([f.content for f in store.facts], ["a", "b"])
        self.assertEqual(store.warnings, [])


class SingleAppendTest(unittest.TestCase):
    """One-element lists use APPEND, never the APPENDS bulk path.

    Real CPython emits EMPTY_LIST, <value>, APPEND for a one-element list, so
    this is the common shape in a pickled Qdrant point — not an edge case.
    """

    def test_single_element_list_round_trips(self) -> None:
        self.assertEqual(read_pickle_safely(pickle.dumps([1])), [1])
        self.assertEqual(read_pickle_safely(pickle.dumps(["one"])), ["one"])

    def test_single_tag_point_round_trips(self) -> None:
        value = {"tags": ["one"], "data": "fact"}
        self.assertEqual(read_pickle_safely(pickle.dumps(value)), value)

    def test_nested_single_element_lists_round_trip(self) -> None:
        value = {"a": [[1]], "b": {"c": ["x"]}}
        self.assertEqual(read_pickle_safely(pickle.dumps(value)), value)

    def test_single_append_onto_a_non_list_is_still_refused(self) -> None:
        # EMPTY_DICT then APPEND: the receiver check must survive the reorder.
        with self.assertRaises(UnsafePickleError):
            read_pickle_safely(b"\x80\x04}K\x01a.")

    def test_single_append_with_an_empty_stack_is_refused(self) -> None:
        with self.assertRaises(UnsafePickleError):
            read_pickle_safely(b"\x80\x04a.")

    def test_crafted_single_append_stream_builds_the_list(self) -> None:
        # EMPTY_LIST, BININT1(7), APPEND is a well-formed one-element list.
        self.assertEqual(read_pickle_safely(b"\x80\x04]K\x07a."), [7])

    def test_single_element_lists_match_across_protocols(self) -> None:
        for protocol in (2, 3, 4, 5):
            for value in ([1], ["one"], {"tags": ["one"]}, {"a": [[1]]}):
                self.assertEqual(
                    read_pickle_safely(pickle.dumps(value, protocol=protocol)),
                    value,
                    f"protocol {protocol} value {value!r}",
                )


class Mem0SingletonPointTest(unittest.TestCase):
    """A collection mixing one- and two-element tag lists loses nothing."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.home = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_three_point_collection_keeps_every_point(self) -> None:
        (self.home / "mem0.json").write_text(
            json.dumps(
                {
                    "mode": "oss",
                    "oss": {
                        "vector_store": {
                            "provider": "qdrant",
                            "config": {"path": "mem0_qdrant"},
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        _write_qdrant(
            self.home / "mem0_qdrant",
            "mem0",
            [
                ("row-1", _point("point-1", "two tags", tags=["alpha", "beta"])),
                ("row-2", _point("point-2", "one tag", tags=["solo"])),
                ("row-3", _point("point-3", "two tags again", tags=["gamma", "delta"])),
            ],
        )

        store = read_mem0(self.home)
        self.assertEqual(store.count, 3)
        self.assertEqual(
            [f.content for f in store.facts],
            ["two tags", "one tag", "two tags again"],
        )
        self.assertEqual(store.facts[1].tags, ["solo"])
        self.assertEqual(store.facts[0].tags, ["alpha", "beta"])
        self.assertEqual(store.warnings, [])

    def test_hostile_points_are_counted_not_fatal(self) -> None:
        (self.home / "mem0.json").write_text(
            json.dumps(
                {
                    "mode": "oss",
                    "oss": {
                        "vector_store": {
                            "provider": "qdrant",
                            "config": {"path": "mem0_qdrant"},
                        }
                    },
                }
            ),
            encoding="utf-8",
        )
        _write_qdrant(
            self.home / "mem0_qdrant",
            "mem0",
            [
                ("row-1", _point("point-1", "one tag", tags=["solo"])),
                # EMPTY_DICT then APPEND: a single-APPEND stream over a non-list.
                ("row-2", b"\x80\x04}K\x01a."),
                # APPEND with nothing on the stack.
                ("row-3", b"\x80\x04a."),
                ("row-4", _point("point-4", "still read", tags=["alpha", "beta"])),
            ],
        )

        store = read_mem0(self.home)
        # A hostile point is counted and skipped; it never aborts the read, and
        # no unclassified exception reaches the caller.
        self.assertEqual([f.content for f in store.facts], ["one tag", "still read"])
        self.assertEqual(len(store.warnings), 1)
        self.assertIn("2 point(s) could not be decoded safely", store.warnings[0])


class _Slotted:
    """Module-level so pickle can reference it by qualified name."""

    __slots__ = ("id", "payload")

    def __init__(self, id: str, payload: dict) -> None:
        self.id = id
        self.payload = payload


class PickleFixtureTest(unittest.TestCase):
    """Real NEWOBJ/BUILD/UUID/POP streams, not only hand-written bytes."""

    def test_pickled_uuid_decodes_to_its_string_form(self) -> None:
        value = uuid.uuid4()
        self.assertEqual(read_pickle_safely(pickle.dumps(value)), value)
        self.assertEqual(str(read_pickle_safely(pickle.dumps(value))), str(value))

    def test_newobj_build_restores_instance_state(self) -> None:
        point = {"__class__": "qdrant_client.http.models.models.PointStruct",
                 "id": "p1", "payload": {"data": "hello"}}
        self.assertEqual(read_pickle_safely(pickle.dumps(point)), point)

    def test_slots_instance_state_is_not_dropped(self) -> None:
        decoded = read_pickle_safely(pickle.dumps(_Slotted("p1", {"data": "hi"})))
        self.assertEqual(decoded, {"id": "p1", "payload": {"data": "hi"}})

    def test_pop_and_pop_mark_keep_the_stack_aligned(self) -> None:
        # K1 K2 POP : one value is discarded, so exactly one remains.
        self.assertEqual(read_pickle_safely(b"\x80\x04K\x01K\x020."), 1)
        # MARK K1 K2 POP_MARK K3 : the whole marked group is discarded.
        self.assertEqual(read_pickle_safely(b"\x80\x04(K\x01K\x021K\x03."), 3)

    def test_tuple_underflow_is_refused(self) -> None:
        with self.assertRaises(UnsafePickleError):
            read_pickle_safely(b"\x80\x04\x95\x05\x00\x00\x00\x00\x00\x00\x00K\x01\x86.")

    def test_append_onto_a_non_list_is_refused(self) -> None:
        # EMPTY_DICT then APPEND: a malformed stream, not a crash.
        with self.assertRaises(UnsafePickleError):
            read_pickle_safely(b"\x80\x04}K\x01a.")

    def test_matches_pickle_loads_across_protocols(self) -> None:
        values = [
            {"a": 1, "b": [1, 2, 3], "c": {"d": None, "e": True}},
            (1, (2, 3), ()),
            list(range(300)),
            "祭 deploy 非常",
            [1.5, -2.0],
            {},
            uuid.uuid4(),
        ]
        for protocol in (2, 3, 4, 5):
            for value in values:
                self.assertEqual(
                    read_pickle_safely(pickle.dumps(value, protocol=protocol)),
                    value,
                    f"protocol {protocol} value {value!r}",
                )


if __name__ == "__main__":
    unittest.main()
