"""Read Hermes memory-provider stores (Mem0 and Enfold) into source IR.

Hermes keeps long-term memory outside ``SOUL.md``/``memories/`` when a memory
provider is configured (``memory.provider`` in ``config.yaml``). Both providers
this adapter supports keep their facts on disk:

* **Mem0 OSS** — a local Qdrant collection at ``<home>/mem0_qdrant``. The
  ``storage.sqlite`` ``points`` table holds one pickled ``PointStruct`` per
  row; the fact text is ``payload.data``.
* **Enfold** — the holographic SQLite fact store at ``<home>/memory_store.db``
  (the ``facts`` table), which is also what the ``hermes-memory-store`` plugin
  writes.

**Why the pickle reader is restricted.** A Qdrant point is a Python pickle, and
``pickle.load`` executes whatever the stream says to. The source home is
migration input, not trusted code, so :func:`read_pickle_safely` walks the
opcode stream with an explicit allowlist and reconstructs only dicts, lists,
tuples, sets and scalars. Anything else raises :class:`UnsafePickleError` and
the store is reported as unreadable rather than executed.

Vectors are read but never imported: LunarWing regenerates embeddings
in-runtime, and the source embedding model is a different one
(``qwen3-embedding-4b-q8`` at 2560 dims in the reference home).

Both readers are read-only (``mode=ro``) and tolerate a missing or foreign
schema, reporting a warning instead of failing the import.
"""

from __future__ import annotations

import pickletools
import sqlite3
from dataclasses import dataclass, field
from pathlib import Path

# Opcodes a Qdrant PointStruct stream actually needs. Everything that can call
# a constructor, import a module or invoke a reduce is absent by construction:
# there is no REDUCE, GLOBAL (bare), INST or OBJ in this set.
_SAFE_OPCODES = frozenset(
    {
        "PROTO", "FRAME", "MEMOIZE", "MARK", "STOP", "POP", "POP_MARK",
        "SHORT_BINUNICODE", "BINUNICODE", "BINUNICODE8", "BINSTRING",
        "SHORT_BINSTRING", "BINBYTES", "SHORT_BINBYTES", "BINBYTES8",
        "BININT", "BININT1", "BININT2", "LONG1", "LONG4", "BINFLOAT",
        "NONE", "NEWTRUE", "NEWFALSE",
        "EMPTY_DICT", "EMPTY_LIST", "EMPTY_TUPLE", "EMPTY_SET",
        "SETITEM", "SETITEMS", "APPEND", "APPENDS", "ADDITEMS",
        "BINPUT", "LONG_BINPUT", "BINGET", "LONG_BINGET",
        "TUPLE", "TUPLE1", "TUPLE2", "TUPLE3",
        "STACK_GLOBAL", "NEWOBJ", "BUILD",
    }
)

# Guard rails: a source store is data, not a reason to exhaust memory.
MAX_PROVIDER_FACTS = 200_000
MAX_PICKLE_BYTES = 64 * 1024 * 1024

# Opcode families, so the interpreter dispatches on a set rather than a chain
# of equality tests.
_NOOP_OPCODES = frozenset({"PROTO", "FRAME", "STOP", "POP", "POP_MARK"})
_MEMO_PUT = frozenset({"BINPUT", "LONG_BINPUT"})
_MEMO_GET = frozenset({"BINGET", "LONG_BINGET"})
_PUSH_ARG_OPCODES = frozenset(
    {
        "SHORT_BINUNICODE", "BINUNICODE", "BINUNICODE8", "BINSTRING",
        "SHORT_BINSTRING", "BINBYTES", "SHORT_BINBYTES", "BINBYTES8",
        "BININT", "BININT1", "BININT2", "LONG1", "LONG4", "BINFLOAT",
    }
)
_PUSH_CONSTANTS: dict[str, object] = {"NONE": None, "NEWTRUE": True, "NEWFALSE": False}
_PUSH_EMPTY: dict[str, type] = {
    "EMPTY_DICT": dict,
    "EMPTY_LIST": list,
    "EMPTY_TUPLE": tuple,
    "EMPTY_SET": set,
}
_INSTANCE_OPCODES = frozenset({"STACK_GLOBAL", "NEWOBJ", "BUILD"})
_BULK_OPCODES = frozenset({"SETITEMS", "APPENDS", "ADDITEMS"})


class UnsafePickleError(Exception):
    """Raised when a pickled point uses an opcode the reader does not allow."""


class ProviderReadError(Exception):
    """Raised when a provider store exists but cannot be read."""


@dataclass
class ProviderFact:
    """One memory fact from a Hermes provider store."""

    provider: str
    # Stable identity in the source store (Mem0 point id / Enfold fact_id).
    source_id: str
    content: str
    category: str = ""
    tags: list[str] = field(default_factory=list)
    created_at: str = ""
    updated_at: str = ""
    # Everything else the provider stored, minus the text and any vector blob.
    attributes: dict[str, object] = field(default_factory=dict)


@dataclass
class ProviderStore:
    """What one provider contributed, plus whatever went wrong reading it."""

    provider: str
    source_path: str
    facts: list[ProviderFact] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)

    @property
    def count(self) -> int:
        return len(self.facts)


# --------------------------------------------------------------------------- #
# Restricted pickle reader
# --------------------------------------------------------------------------- #


def read_pickle_safely(blob: bytes) -> object:
    """Reconstruct a pickled value without executing any of it.

    Only the opcodes in :data:`_SAFE_OPCODES` are honoured; ``STACK_GLOBAL``
    and ``NEWOBJ`` are accepted because a Qdrant ``PointStruct`` is a class
    instance, but the class is recorded as data and never called — ``NEWOBJ``
    builds a plain dict and ``BUILD`` copies state into it. Any other opcode
    raises, so a hostile store fails closed.
    """
    if len(blob) > MAX_PICKLE_BYTES:
        raise UnsafePickleError(f"pickle is {len(blob)} bytes (> {MAX_PICKLE_BYTES})")

    stack: list[object] = []
    memo: dict[int, object] = {}
    marks: list[int] = []

    try:
        for opcode, arg, _pos in pickletools.genops(blob):
            name = opcode.name
            if name not in _SAFE_OPCODES:
                raise UnsafePickleError(f"opcode {name} is not allowed in a provider point")
            _step(name, arg, stack, memo, marks)
    except (ValueError, IndexError, KeyError, TypeError) as exc:
        # A truncated or malformed stream is not a reason to fail the import;
        # the caller counts it as an unreadable point.
        raise UnsafePickleError(f"malformed pickle stream: {exc}") from exc

    if len(stack) != 1:
        raise UnsafePickleError(f"pickle left {len(stack)} values on the stack")
    return stack[0]


def _step(
    name: str,
    arg: object,
    stack: list[object],
    memo: dict[int, object],
    marks: list[int],
) -> None:
    """Apply one allowed opcode, dispatching on its family."""
    if name in _NOOP_OPCODES:
        return
    if name in _MEMO_PUT or name == "MEMOIZE":
        _memo_put(name, arg, stack, memo)
    elif name in _MEMO_GET:
        stack.append(memo[int(arg)])  # type: ignore[arg-type]
    elif name == "MARK":
        marks.append(len(stack))
    elif name in _PUSH_ARG_OPCODES:
        stack.append(arg)
    elif name in _PUSH_CONSTANTS:
        stack.append(_PUSH_CONSTANTS[name])
    elif name in _PUSH_EMPTY:
        stack.append(_PUSH_EMPTY[name]())
    elif name in _INSTANCE_OPCODES:
        _apply_instance(name, stack)
    elif name == "SETITEM":
        # Pop both operands before naming the target: taking stack[-1] first
        # would read the key, not the container it belongs to.
        value = stack.pop()
        key = stack.pop()
        stack[-1][key] = value  # type: ignore[index]
    elif name == "APPEND":
        stack[-1].append(stack.pop())  # type: ignore[union-attr]
    elif name in _BULK_OPCODES:
        _apply_bulk(name, _pop_mark(stack, marks), stack[-1])
    elif name.startswith("TUPLE"):
        _apply_tuple(name, stack, marks)
    else:  # pragma: no cover - the allowlist above is exhaustive
        raise UnsafePickleError(f"unhandled opcode {name}")


def _memo_put(
    name: str, arg: object, stack: list[object], memo: dict[int, object]
) -> None:
    key = len(memo) if name == "MEMOIZE" else int(arg)  # type: ignore[arg-type]
    memo[key] = stack[-1]


def _apply_instance(name: str, stack: list[object]) -> None:
    """Handle the three opcodes that describe a class instance.

    The class is recorded as data and never called: ``NEWOBJ`` builds a plain
    dict and ``BUILD`` copies state into it.
    """
    if name == "STACK_GLOBAL":
        cls_name = stack.pop()
        module = stack.pop()
        stack.append({"__class__": f"{module}.{cls_name}"})
    elif name == "NEWOBJ":
        _args = stack.pop()
        _cls = stack.pop()
        stack.append({})
    else:
        _apply_build(stack.pop(), stack[-1])


def _apply_tuple(name: str, stack: list[object], marks: list[int]) -> None:
    if name == "TUPLE":
        items = _pop_mark(stack, marks)
    else:
        count = int(name[-1])
        items = stack[-count:]
        del stack[-count:]
    stack.append(tuple(items))


def _pop_mark(stack: list[object], marks: list[int]) -> list[object]:
    if not marks:
        raise UnsafePickleError("bulk opcode without a mark")
    start = marks.pop()
    items = stack[start:]
    del stack[start:]
    return items


def _apply_build(state: object, target: object) -> None:
    """Copy a BUILD state mapping into the instance dict, never calling it."""
    if not isinstance(state, dict) or not isinstance(target, dict):
        return
    inner = state.get("__dict__")
    if isinstance(inner, dict):
        target.update(inner)
    for key, value in state.items():
        if key != "__dict__":
            target[key] = value


def _apply_bulk(name: str, items: list[object], target: object) -> None:
    if name == "SETITEMS":
        for i in range(0, len(items) - 1, 2):
            target[items[i]] = items[i + 1]  # type: ignore[index]
    elif name == "APPENDS":
        target.extend(items)  # type: ignore[union-attr]
    else:
        target.update(items)  # type: ignore[union-attr]


# --------------------------------------------------------------------------- #
# Mem0 (OSS / local Qdrant)
# --------------------------------------------------------------------------- #


def read_mem0(home: Path) -> ProviderStore | None:
    """Read Mem0's local Qdrant collection, or ``None`` when there is none.

    Only the local store is readable: Mem0's platform and self-hosted modes keep
    facts behind an API, so those are reported as not importable rather than
    silently skipped.
    """
    config = _read_json(home / "mem0.json")
    if config is None:
        return None

    mode = str(config.get("mode") or "platform")
    store = ProviderStore(provider="mem0", source_path=str(home / "mem0.json"))
    if mode != "oss":
        store.warnings.append(
            f"mem0 mode '{mode}' keeps facts behind an API — not importable from disk"
        )
        return store

    vector_store = (config.get("oss") or {}).get("vector_store") or {}
    raw_path = str(vector_store.get("config", {}).get("path") or "mem0_qdrant")
    store.source_path = str(_expand(raw_path, home))

    if str(vector_store.get("provider") or "qdrant") != "qdrant":
        store.warnings.append(
            f"mem0 vector store '{vector_store.get('provider')}' is not a local Qdrant "
            f"collection — not importable from disk"
        )
        return store

    _read_qdrant_points(Path(store.source_path), store)
    return store


def _read_qdrant_points(root: Path, store: ProviderStore) -> None:
    collections = sorted(p for p in (root / "collection").glob("*") if p.is_dir())
    if not collections:
        store.warnings.append(f"no Qdrant collections under {root}")
        return

    for collection in collections:
        db = collection / "storage.sqlite"
        if not db.is_file():
            store.warnings.append(f"{collection.name}: no storage.sqlite")
            continue
        _read_points_db(db, collection.name, store)


def _read_points_db(db: Path, collection: str, store: ProviderStore) -> None:
    try:
        conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    except sqlite3.Error as exc:
        store.warnings.append(f"{collection}: could not open storage.sqlite: {exc}")
        return
    try:
        rows = conn.execute("SELECT id, point FROM points").fetchall()
    except sqlite3.Error as exc:
        store.warnings.append(f"{collection}: no readable points table: {exc}")
        return
    finally:
        conn.close()

    if len(rows) > MAX_PROVIDER_FACTS:
        store.warnings.append(
            f"{collection}: {len(rows)} points (> {MAX_PROVIDER_FACTS}); "
            f"only the first {MAX_PROVIDER_FACTS} were read"
        )
        rows = rows[:MAX_PROVIDER_FACTS]

    unreadable = 0
    for raw_id, blob in rows:
        try:
            point = read_pickle_safely(bytes(blob))
        except (UnsafePickleError, ValueError, IndexError, KeyError, TypeError):
            unreadable += 1
            continue
        fact = _mem0_fact(point, raw_id, collection)
        if fact is not None:
            store.facts.append(fact)

    if unreadable:
        store.warnings.append(
            f"{collection}: {unreadable} point(s) could not be decoded safely and were skipped"
        )


def _mem0_fact(point: object, raw_id: object, collection: str) -> ProviderFact | None:
    if not isinstance(point, dict):
        return None
    payload = point.get("payload")
    if not isinstance(payload, dict):
        return None
    content = payload.get("data")
    if not isinstance(content, str) or not content.strip():
        return None

    point_id = str(point.get("id") or _decode_point_id(raw_id))
    # Promote the fields that have a home on ProviderFact; the rest stays in
    # attributes so nothing the source stored is lost.
    promoted = ("data", "text_lemmatized", "hash", "category", "tags", "created_at", "updated_at")
    attributes = {
        key: value for key, value in payload.items() if key not in promoted and _is_scalar(value)
    }
    attributes["collection"] = collection
    return ProviderFact(
        provider="mem0",
        source_id=point_id,
        content=content,
        category=str(payload.get("category") or ""),
        tags=_as_tags(payload.get("tags")),
        created_at=str(payload.get("created_at") or ""),
        updated_at=str(payload.get("updated_at") or ""),
        attributes=attributes,
    )


def _decode_point_id(raw_id: object) -> str:
    """Qdrant stores the row id as a pickled UUID; fall back to the raw bytes."""
    if isinstance(raw_id, bytes):
        try:
            return read_pickle_safely(raw_id)  # type: ignore[return-value]
        except (UnsafePickleError, ValueError, IndexError, KeyError, TypeError):
            return raw_id.hex()[:32]
    return str(raw_id)


# --------------------------------------------------------------------------- #
# Enfold (holographic SQLite fact store)
# --------------------------------------------------------------------------- #


def read_enfold(home: Path, config: dict | None = None) -> ProviderStore | None:
    """Read the Enfold fact store, or ``None`` when there is none.

    Enfold and the ``hermes-memory-store`` plugin share one SQLite schema and
    one default path, so this reads whichever of the two is present.
    """
    db = _enfold_db_path(home, config or {})
    if not db.is_file():
        return None

    store = ProviderStore(provider="enfold", source_path=str(db))
    try:
        conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    except sqlite3.Error as exc:
        store.warnings.append(f"could not open {db.name}: {exc}")
        return store

    conn.row_factory = sqlite3.Row
    try:
        _read_enfold_facts(conn, store)
    finally:
        conn.close()
    return store


def _enfold_db_path(home: Path, config: dict) -> Path:
    """Resolve the store path: plugin config first, then the shared default."""
    plugins = config.get("plugins")
    if isinstance(plugins, dict):
        for section in plugins.values():
            if not isinstance(section, dict):
                continue
            raw = section.get("db_path")
            if isinstance(raw, str) and raw.strip():
                return _expand(raw, home)
    return home / "memory_store.db"


def _read_enfold_facts(conn: sqlite3.Connection, store: ProviderStore) -> None:
    columns = _table_columns(conn, "facts")
    if not columns:
        store.warnings.append("no facts table — not an Enfold store")
        return

    # Superseded and invalidated facts are history, not current memory.
    where = " WHERE invalid_at IS NULL AND superseded_by IS NULL" if "invalid_at" in columns else ""
    try:
        rows = conn.execute(f"SELECT * FROM facts{where} ORDER BY fact_id").fetchall()
    except sqlite3.Error as exc:
        store.warnings.append(f"could not read facts: {exc}")
        return

    if len(rows) > MAX_PROVIDER_FACTS:
        store.warnings.append(
            f"{len(rows)} facts (> {MAX_PROVIDER_FACTS}); only the first "
            f"{MAX_PROVIDER_FACTS} were read"
        )
        rows = rows[:MAX_PROVIDER_FACTS]

    for row in rows:
        fact = _enfold_fact(row)
        if fact is not None:
            store.facts.append(fact)


def _enfold_fact(row: sqlite3.Row) -> ProviderFact | None:
    data = {key: row[key] for key in row.keys()}
    content = data.get("content")
    if not isinstance(content, str) or not content.strip():
        return None

    # Promote the fields that have a home on ProviderFact; the rest stays in
    # attributes so nothing the source stored is lost.
    promoted = (
        "content", "hrr_vector", "fact_id", "category", "tags", "created_at", "updated_at",
    )
    attributes = {
        key: value for key, value in data.items() if key not in promoted and _is_scalar(value)
    }
    return ProviderFact(
        provider="enfold",
        source_id=str(data.get("fact_id", "")),
        content=content,
        category=str(data.get("category") or ""),
        tags=_as_tags(data.get("tags")),
        created_at=str(data.get("created_at") or ""),
        updated_at=str(data.get("updated_at") or ""),
        attributes=attributes,
    )


# --------------------------------------------------------------------------- #
# helpers
# --------------------------------------------------------------------------- #


def read_providers(home: Path, config: dict | None = None) -> list[ProviderStore]:
    """Read every memory provider this adapter understands."""
    stores = [read_mem0(home), read_enfold(home, config)]
    return [store for store in stores if store is not None]


def _table_columns(conn: sqlite3.Connection, table: str) -> set[str]:
    try:
        return {str(row[1]) for row in conn.execute(f'PRAGMA table_info("{table}")')}
    except sqlite3.Error:
        return set()


def _read_json(path: Path) -> dict | None:
    import json

    if not path.is_file():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return data if isinstance(data, dict) else None


def _expand(raw: str, home: Path) -> Path:
    """Resolve a Hermes path that may use ``~`` or ``$HERMES_HOME``."""
    text = raw.replace("$HERMES_HOME", str(home))
    if text.startswith("~/"):
        return Path.home() / text[2:]
    path = Path(text)
    return path if path.is_absolute() else home / path


def _is_scalar(value: object) -> bool:
    return isinstance(value, (str, int, float, bool)) or value is None


def _as_tags(value: object) -> list[str]:
    if isinstance(value, str):
        return [part.strip() for part in value.split(",") if part.strip()]
    if isinstance(value, (list, tuple)):
        return [str(item).strip() for item in value if str(item).strip()]
    return []
