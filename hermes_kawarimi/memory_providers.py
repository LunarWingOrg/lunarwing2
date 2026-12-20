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
from urllib.parse import quote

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
        "STACK_GLOBAL", "GLOBAL", "NEWOBJ", "BUILD",
    }
)

# The only classes a reader will reconstruct from a stream. A pickled UUID is
# common in Qdrant id columns; everything else stays a ``{"__class__": ...}``
# marker, because building an arbitrary object from untrusted input is the
# thing this reader exists to avoid.
_ALLOWED_CLASSES = frozenset({"uuid.UUID"})

# Guard rails: a source store is data, not a reason to exhaust memory.
MAX_PROVIDER_FACTS = 200_000
MAX_PICKLE_BYTES = 64 * 1024 * 1024

# Opcode families, so the interpreter dispatches on a set rather than a chain
# of equality tests.
_NOOP_OPCODES = frozenset({"PROTO", "FRAME", "STOP"})
# POP/POP_MARK are *not* no-ops: popping one stack entry is how a stream
# discards a value, and skipping them leaves the stack (and every later
# MARK-relative index) one entry out of step.
_STACK_OPCODES = frozenset({"POP", "POP_MARK"})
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
_INSTANCE_OPCODES = frozenset({"STACK_GLOBAL", "GLOBAL", "NEWOBJ", "BUILD"})
_BULK_OPCODES = frozenset({"SETITEMS", "APPENDS", "ADDITEMS"})


class UnsafePickleError(Exception):
    """Raised when a pickled point uses an opcode the reader does not allow."""


class ProviderReadError(Exception):
    """Raised when a provider store exists but cannot be read."""


class ProviderPathError(Exception):
    """Raised when a provider path resolves outside the Hermes home."""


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

    Only the opcodes in :data:`_SAFE_OPCODES` are honoured. ``STACK_GLOBAL``
    records the class as data and never imports it; ``NEWOBJ`` builds either an
    allowlisted instance (:data:`_ALLOWED_CLASSES`, constructed with no call
    into the class) or a plain dict, and ``BUILD`` copies state into it. Any
    other opcode raises, so a hostile store fails closed.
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
    except (ValueError, IndexError, KeyError, TypeError, AttributeError) as exc:
        # A truncated, malformed or type-inconsistent stream is not a reason to
        # fail the import; the caller counts it as an unreadable point.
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
    if name in _STACK_OPCODES:
        _apply_stack_op(name, stack, marks)
    elif name in _MEMO_PUT or name == "MEMOIZE":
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
        if name == "GLOBAL":
            # Protocol-2 spelling of STACK_GLOBAL: the class name is a literal
            # in the stream rather than two stack values.
            module, _, cls_name = str(arg).partition(" ")
            stack.append({"__class__": f"{module}.{cls_name}"})
            return
        _apply_instance(name, stack)
    elif name == "SETITEM":
        # Pop both operands before naming the target: taking stack[-1] first
        # would read the key, not the container it belongs to.
        value = stack.pop()
        key = stack.pop()
        stack[-1][key] = value  # type: ignore[index]
    elif name == "APPEND":
        # Same ordering trap as SETITEM: resolve the receiver only after the
        # value is off the stack, or a one-element list reads its own value as
        # the container. Real streams emit APPEND (not APPENDS) for every
        # single-element list, so this arm is the common case.
        value = stack.pop()
        target = stack[-1]
        if not isinstance(target, list):
            raise UnsafePickleError(f"APPEND target is {type(target).__name__}, not a list")
        target.append(value)
    elif name in _BULK_OPCODES:
        _apply_bulk(name, _pop_mark(stack, marks), stack[-1])
    elif name.startswith("TUPLE"):
        _apply_tuple(name, stack, marks)
    else:  # pragma: no cover - the allowlist above is exhaustive
        raise UnsafePickleError(f"unhandled opcode {name}")


def _apply_stack_op(name: str, stack: list[object], marks: list[int]) -> None:
    """Apply POP (one value) or POP_MARK (everything back to the last mark)."""
    if name == "POP":
        if not stack:
            raise UnsafePickleError("POP on an empty stack")
        stack.pop()
        return
    if not marks:
        raise UnsafePickleError("POP_MARK without a mark")
    start = marks.pop()
    del stack[start:]


def _memo_put(
    name: str, arg: object, stack: list[object], memo: dict[int, object]
) -> None:
    key = len(memo) if name == "MEMOIZE" else int(arg)  # type: ignore[arg-type]
    memo[key] = stack[-1]


def _apply_instance(name: str, stack: list[object]) -> None:
    """Handle the three opcodes that describe a class instance.

    The class is recorded as data and never called: ``NEWOBJ`` builds either an
    allowlisted instance (constructed without invoking the class) or a plain
    dict, and ``BUILD`` copies state into it.
    """
    if name == "STACK_GLOBAL":
        cls_name = stack.pop()
        module = stack.pop()
        stack.append({"__class__": f"{module}.{cls_name}"})
    elif name == "NEWOBJ":
        _args = stack.pop()
        marker = stack.pop()
        stack.append(_new_instance(marker))
    else:
        _apply_build(stack.pop(), stack[-1])


def _new_instance(marker: object) -> object:
    """Build the object a ``NEWOBJ`` refers to, or a plain dict for the rest."""
    if isinstance(marker, dict) and marker.get("__class__") in _ALLOWED_CLASSES:
        # ``object.__new__`` only allocates; the class body never runs. BUILD
        # then fills in the state.
        import uuid

        return uuid.UUID.__new__(uuid.UUID)
    return {}


def _apply_tuple(name: str, stack: list[object], marks: list[int]) -> None:
    if name == "TUPLE":
        items = _pop_mark(stack, marks)
    else:
        count = int(name[-1])
        if len(stack) < count:
            raise UnsafePickleError(f"{name} needs {count} values, stack has {len(stack)}")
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
    """Copy a BUILD state into the instance, never calling the class.

    A class with ``__slots__`` (and no ``__dict__``) pickles its state as a
    ``(dict_state, slot_state)`` pair rather than a mapping, so both shapes are
    handled here; dropping the pair silently loses every field.
    """
    if isinstance(state, (tuple, list)):
        if len(state) == 2:
            for part in state:
                if isinstance(part, dict):
                    _apply_state(part, target)
        return
    if not isinstance(state, dict):
        return
    inner = state.get("__dict__")
    if isinstance(inner, dict):
        _apply_state(inner, target)
    slots = state.get("__slots__")
    if isinstance(slots, (tuple, list)):
        _apply_slots(slots, state, target)
    for key, value in state.items():
        if key not in ("__dict__", "__slots__"):
            _apply_state({key: value}, target)


def _apply_slots(slots: object, state: dict, target: object) -> None:
    """Apply the ``__slots__`` tuple form of BUILD state, in slot order."""
    if not isinstance(slots, (tuple, list)):
        return
    for name in slots:
        if isinstance(name, str) and name in state:
            _apply_state({name: state[name]}, target)


def _apply_state(fields: dict, target: object) -> None:
    """Write one mapping of fields into a dict, or via ``__setstate__``."""
    if isinstance(target, dict):
        target.update(fields)
        return
    setter = getattr(type(target), "__setstate__", None)
    if setter is not None:
        setter(target, fields)


def _apply_bulk(name: str, items: list[object], target: object) -> None:
    if name == "SETITEMS":
        if not isinstance(target, dict):
            raise UnsafePickleError(f"SETITEMS target is {type(target).__name__}, not a dict")
        for i in range(0, len(items) - 1, 2):
            target[items[i]] = items[i + 1]
    elif name == "APPENDS":
        if not isinstance(target, list):
            raise UnsafePickleError(f"APPENDS target is {type(target).__name__}, not a list")
        target.extend(items)
    else:
        if not isinstance(target, set):
            raise UnsafePickleError(f"ADDITEMS target is {type(target).__name__}, not a set")
        target.update(items)


# --------------------------------------------------------------------------- #
# Mem0 (OSS / local Qdrant)
# --------------------------------------------------------------------------- #


def read_mem0(home: Path) -> ProviderStore | None:
    """Read Mem0's local Qdrant collection, or ``None`` when there is none.

    Only the local store is readable: Mem0's platform and self-hosted modes keep
    facts behind an API, so those are reported as not importable rather than
    silently skipped. A configured path that resolves outside *home* is refused
    outright (:class:`ProviderPathError`) rather than read.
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
    try:
        resolved = _expand(raw_path, home)
    except ProviderPathError as exc:
        store.warnings.append(f"refused mem0 vector store path: {exc}")
        return store
    store.source_path = str(resolved)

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
        conn = sqlite3.connect(_readonly_uri(db), uri=True)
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
            return str(read_pickle_safely(raw_id))
        except (UnsafePickleError, ValueError, IndexError, KeyError, TypeError):
            return raw_id.hex()[:32]
    return str(raw_id)


# --------------------------------------------------------------------------- #
# Enfold (holographic SQLite fact store)
# --------------------------------------------------------------------------- #


def read_enfold(home: Path, config: dict | None = None) -> ProviderStore | None:
    """Read the Enfold fact store, or ``None`` when there is none.

    Enfold and the ``hermes-memory-store`` plugin share one SQLite schema and
    one default path, so this reads whichever of the two is present. A
    configured ``db_path`` that resolves outside *home* is refused outright
    (:class:`ProviderPathError`) rather than read.
    """
    try:
        db = _enfold_db_path(home, config or {})
    except ProviderPathError as exc:
        # Refused, not read: the path came from plugin config in an untrusted
        # home, and --apply runs as root.
        store = ProviderStore(provider="enfold", source_path=str(home / "memory_store.db"))
        store.warnings.append(f"refused enfold db_path: {exc}")
        return store
    if not db.is_file():
        return None
    store = ProviderStore(provider="enfold", source_path=str(db))
    try:
        conn = sqlite3.connect(_readonly_uri(db), uri=True)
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

    # Superseded and invalidated facts are history, not current memory. Each
    # predicate is built only when its column exists: a store that carries just
    # one of the two must still be filtered by it, and one that carries neither
    # must not be filtered at all.
    predicates = [
        f'"{column}" IS NULL'
        for column in ("invalid_at", "superseded_by")
        if column in columns
    ]
    where = f" WHERE {' AND '.join(predicates)}" if predicates else ""
    order = ' ORDER BY "fact_id"' if "fact_id" in columns else ""
    try:
        rows = conn.execute(f"SELECT * FROM facts{where}{order}").fetchall()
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
    """Resolve a Hermes path that may use ``~`` or ``$HERMES_HOME``.

    The source home is untrusted input and ``--apply`` runs as root, so the
    resolved path is confined to *home*: ``~`` is read as the Hermes home
    (never ``Path.home()``, which is root's own home under ``sudo``), and a
    path that escapes *home* — absolute, ``../``, or through a symlink — is
    refused rather than read.
    """
    text = raw.strip()
    if not text:
        raise ProviderPathError("empty provider path")
    text = text.replace("$HERMES_HOME", str(home))
    if text == "~":
        return home.resolve()
    if text.startswith("~/"):
        text = text[2:]
    candidate = Path(text)
    if not candidate.is_absolute():
        candidate = home / candidate

    resolved = candidate.resolve()
    root = home.resolve()
    if resolved != root and root not in resolved.parents:
        raise ProviderPathError(
            f"provider path {raw!r} resolves to {resolved} — outside the Hermes home {root}"
        )
    return resolved


def _readonly_uri(db: Path) -> str:
    """A read-only SQLite URI whose path is percent-encoded.

    An unencoded ``?`` or ``#`` in the path would be read as the start of the
    URI query or fragment, so the file opened would not be the one requested.
    """
    return f"file:{quote(str(db.resolve()))}?mode=ro"


def _is_scalar(value: object) -> bool:
    return isinstance(value, (str, int, float, bool)) or value is None


def _as_tags(value: object) -> list[str]:
    if isinstance(value, str):
        return [part.strip() for part in value.split(",") if part.strip()]
    if isinstance(value, (list, tuple)):
        return [str(item).strip() for item in value if str(item).strip()]
    return []
