"""Populate a libSQL tenant through the libSQL driver, maintaining the vector index.

LunarWing's libSQL backend (``ic/src/db/libsql_migrations.rs``) mirrors the
PostgreSQL schema with four differences that matter to a writer:

* timestamps are **TEXT** in ``%Y-%m-%dT%H:%M:%fZ`` form (``_fmt_ts``), not
  ``TIMESTAMPTZ``;
* ``metadata`` / ``value`` / ``data`` are **TEXT** JSON, not ``JSONB``;
* ``conversation_messages`` has no ``write_order`` identity column, so message
  order is insertion order (rowid) and the PostgreSQL tie-repair machinery does
  not apply — rows are written in source order and retired rows are deleted by
  id;
* when embeddings are enabled the daemon rebuilds ``memory_chunks.embedding``
  as ``F32_BLOB(N)`` and indexes it with ``libsql_vector_idx``
  (``ic/src/db/libsql/workspace.rs::ensure_vector_index``), which **rejects a
  vector whose dimension differs from N on insert**.

That last point is why the standard ``sqlite3`` module cannot be used: it has
no ``libsql_vector_idx()``, so a write through it would silently leave the
tenant without the index the runtime's ``vector_top_k`` search needs. This
module therefore requires the ``libsql`` driver (declared in
``hermes_kawarimi/requirements.txt``) and binds embeddings as exactly
``N * 4`` little-endian f32 bytes, the encoding ``insert_chunk`` and
``replace_chunks`` use.

Nothing here provisions a tenant or decides whether an import is allowed: that
stays in ``libsql_path`` and ``loader``.
"""

from __future__ import annotations

import json
import struct
import time
import uuid
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path

from hermes_kawarimi.embeddings import (
    EmbeddingError,
    EmbeddingSettings,
    chunk_document,
    embed_batch,
    is_search_indexable_path,
)
from hermes_kawarimi.model import MappedAgent, MappedConversation, MappedMemoryDoc

_SCHEMA_SENTINEL_TABLE = "memory_documents"
_SCHEMA_POLL_INTERVAL = 2.0

# ic/src/db/libsql/workspace.rs::ensure_vector_index records the active
# dimension in the reserved _migrations row version 0.
VECTOR_DIMENSION_ROW = 0
VECTOR_INDEX_NAME = "idx_memory_chunks_embedding"

# Tables compared when an independent replica is checked against the primary.
COMPARED_TABLES = (
    "memory_documents",
    "memory_chunks",
    "conversations",
    "conversation_messages",
    "agent_jobs",
    "job_events",
    "settings",
    "secrets",
)


class LibSqlStoreError(Exception):
    """Raised when a libSQL tenant cannot be populated as requested."""


def driver_available() -> bool:
    """True when the libSQL driver (which provides ``libsql_vector_idx``) imports."""
    try:
        import libsql  # noqa: F401
    except ImportError:
        return False
    return True


def _connect(path: Path):
    """Open the tenant database through the libSQL driver."""
    import libsql

    return libsql.connect(str(path))


def _changes(cur) -> int:
    """Rows the last statement changed.

    The driver's ``cursor.rowcount`` accumulates across statements, so it
    cannot answer "did this UPDATE match anything"; ``changes()`` can.
    """
    row = cur.execute("SELECT changes()").fetchone()
    return 0 if row is None else int(row[0])


def resolve_path(env: dict[str, str]) -> Path:
    """The tenant's database file, resolved the way ``DatabaseConfig`` does."""
    explicit = (env.get("LIBSQL_PATH") or "").strip()
    if explicit:
        return Path(explicit)
    base = (env.get("LUNARWING_BASE_DIR") or "").strip()
    if not base:
        raise LibSqlStoreError(
            "libSQL tenant env has neither LIBSQL_PATH nor LUNARWING_BASE_DIR"
        )
    return Path(base) / "lunarwing.db"


def remote_replica_requested(env: dict[str, str]) -> bool:
    return bool((env.get("LIBSQL_URL") or "").strip())


def wait_for_schema(path: Path, wait_seconds: int) -> None:
    """Poll until the daemon's first boot has created the schema."""
    deadline = time.monotonic() + wait_seconds
    last_error = ""
    while time.monotonic() < deadline:
        if path.is_file():
            try:
                conn = _connect(path)
                try:
                    cur = conn.cursor()
                    row = cur.execute(
                        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
                        (_SCHEMA_SENTINEL_TABLE,),
                    ).fetchone()
                finally:
                    conn.close()
                if row:
                    return
            except Exception as exc:  # database not ready yet
                last_error = str(exc)
        time.sleep(_SCHEMA_POLL_INTERVAL)
    raise TimeoutError(
        f"schema table '{_SCHEMA_SENTINEL_TABLE}' did not appear in {path} within "
        f"{wait_seconds}s after start-tenant" + (f" (last error: {last_error})" if last_error else "")
    )


def vector_index_dimension(cur) -> int | None:
    """The dimension ``ensure_vector_index`` recorded, or None when unindexed."""
    row = cur.execute(
        "SELECT name FROM _migrations WHERE version = ?", (VECTOR_DIMENSION_ROW,)
    ).fetchone()
    if row is None or row[0] is None:
        return None
    try:
        dimension = int(row[0])
    except (TypeError, ValueError):
        return None
    return dimension if dimension > 0 else None


def vector_index_present(cur) -> bool:
    """True when the runtime's ``libsql_vector_idx`` index exists on the chunks."""
    row = cur.execute(
        "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?",
        (VECTOR_INDEX_NAME,),
    ).fetchone()
    return row is not None


def f32_blob(vector: list[float]) -> bytes:
    """Little-endian f32 bytes, matching ``insert_chunk`` in the runtime."""
    return struct.pack(f"<{len(vector)}f", *vector)


# --------------------------------------------------------------------------- #
# populate
# --------------------------------------------------------------------------- #


def populate(
    path: Path,
    owner_id: str,
    mapped: MappedAgent,
    *,
    embeddings: EmbeddingSettings | None = None,
    warnings: list[str] | None = None,
    require_indexed_vectors: bool = False,
) -> dict[str, int]:
    """Write every mapped row into the libSQL database in one transaction.

    ``require_indexed_vectors`` refuses to write when the tenant has embedding
    settings but no vector index: the runtime's ``vector_top_k`` search cannot
    use such a tenant, so populating it would report a working import that is
    not one.
    """
    if not driver_available():
        raise LibSqlStoreError(
            "the libsql driver is not installed; it is the only writer that can "
            "maintain libsql_vector_idx() (pip install -r hermes_kawarimi/requirements.txt)"
        )
    conn = _connect(path)
    try:
        cur = conn.cursor()
        dimension = vector_index_dimension(cur)
        _check_vector_index(cur, dimension, embeddings, require_indexed_vectors)
        dirty = _write_memory_docs(cur, owner_id, mapped.memory_docs)
        for conv in mapped.conversations:
            _write_conversation(cur, owner_id, conv)
        _write_settings(cur, owner_id, mapped)
        _write_jobs(cur, owner_id, mapped)
        counts = _write_chunks(
            cur, owner_id, mapped.memory_docs, dirty, embeddings, warnings, dimension
        )
        conn.commit()
    except Exception:
        conn.rollback()
        raise
    finally:
        conn.close()

    return {
        "memory_docs": len(mapped.memory_docs),
        "conversations": len(mapped.conversations),
        "messages": mapped.message_count,
        "settings": len(mapped.settings),
        "jobs": len(mapped.jobs),
        "job_events": mapped.job_event_count,
        **counts,
    }


def _check_vector_index(
    cur,
    dimension: int | None,
    embeddings: EmbeddingSettings | None,
    require_indexed_vectors: bool,
) -> None:
    """Refuse a tenant whose chunk table cannot hold the vectors we would write."""
    if not require_indexed_vectors:
        return
    if dimension is None or not vector_index_present(cur):
        raise LibSqlStoreError(
            f"tenant has no {VECTOR_INDEX_NAME} vector index; start the daemon once "
            "with EMBEDDING_ENABLED=true so ensure_vector_index() creates it"
        )
    if embeddings is not None and embeddings.usable and embeddings.dimension != dimension:
        raise LibSqlStoreError(
            f"vector index dimension {dimension} does not match the importer's "
            f"{embeddings.dimension}; libsql_vector_idx rejects mismatched vectors on insert"
        )


# --------------------------------------------------------------------------- #
# memory documents + chunks
# --------------------------------------------------------------------------- #


def _write_memory_docs(cur, owner_id: str, docs: list[MappedMemoryDoc]) -> list[str]:
    """Upsert every document; return the paths whose projection is now stale."""
    dirty: list[str] = []
    for doc in docs:
        metadata = json.dumps({**doc.metadata, "kawarimi_index_version": 1})
        if _invalidate_document(cur, owner_id, doc, metadata):
            _retire_chunks(cur, owner_id, doc.path)
            dirty.append(doc.path)
        elif _insert_document(cur, owner_id, doc, metadata):
            dirty.append(doc.path)
    return dirty


def _invalidate_document(cur, owner_id: str, doc: MappedMemoryDoc, metadata: str) -> bool:
    """Clear the outbox marker when the stored row no longer matches the source.

    Same rule as the PostgreSQL writer (WI#1251): a changed, unversioned or
    unindexed row clears ``indexed_at`` and retires its chunks; an identical
    versioned indexed row keeps the projection it already has.
    """
    cur.execute(
        "UPDATE memory_documents SET content = ?, metadata = ?, "
        "updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), indexed_at = NULL "
        "WHERE user_id = ? AND agent_id IS NULL AND path = ? "
        "AND (indexed_at IS NULL "
        "OR (content <> '' AND NOT EXISTS (SELECT 1 FROM memory_chunks "
        "WHERE document_id = memory_documents.id)) "
        "OR content IS NOT ? OR metadata IS NOT ?)",
        (doc.content, metadata, owner_id, doc.path, doc.content, metadata),
    )
    return _changes(cur) > 0


def _insert_document(cur, owner_id: str, doc: MappedMemoryDoc, metadata: str) -> bool:
    """Insert a document that is not there yet; False when it already existed.

    ``INSERT OR IGNORE`` is required: the uniqueness that matters is the
    expression index ``idx_memory_documents_unique_path(user_id,
    COALESCE(agent_id, ''), path)``, which a column-list ``ON CONFLICT`` cannot
    name — a NULL ``agent_id`` would raise ``UNIQUE constraint failed`` instead.
    """
    cur.execute(
        "INSERT OR IGNORE INTO memory_documents "
        "(id, user_id, agent_id, path, content, metadata) VALUES (?, ?, NULL, ?, ?, ?)",
        (str(uuid.uuid4()), owner_id, doc.path, doc.content, metadata),
    )
    return _changes(cur) > 0


def _retire_chunks(cur, owner_id: str, path: str) -> None:
    """Drop the chunk projection of one document (idempotent)."""
    cur.execute(
        "DELETE FROM memory_chunks WHERE document_id IN ("
        "SELECT id FROM memory_documents "
        "WHERE user_id = ? AND agent_id IS NULL AND path = ?)",
        (owner_id, path),
    )


def _write_chunks(
    cur,
    owner_id: str,
    docs: list[MappedMemoryDoc],
    dirty: list[str],
    embeddings: EmbeddingSettings | None,
    warnings: list[str] | None,
    index_dimension: int | None,
) -> dict[str, int]:
    """Rebuild chunks for the documents this run changed, then stamp them."""
    counts = {"chunks": 0, "embedded_chunks": 0}
    if not dirty:
        return counts
    stale = set(dirty)
    for doc in docs:
        if doc.path not in stale or not is_search_indexable_path(doc.path):
            continue
        texts = chunk_document(doc.content)
        if not texts:
            continue
        document_id = _document_id(cur, owner_id, doc.path)
        if document_id is None:
            continue
        vectors = _embed_chunks(embeddings, texts, warnings)
        _insert_chunks(cur, document_id, texts, vectors, counts, index_dimension, warnings)
        # Same transaction as the chunks, mirroring replace_chunks: the
        # projection is current, so the runtime repair sweep must not re-chunk.
        cur.execute(
            "UPDATE memory_documents SET indexed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') "
            "WHERE user_id = ? AND agent_id IS NULL AND path = ?",
            (owner_id, doc.path),
        )
    return counts


def _document_id(cur, owner_id: str, path: str) -> str | None:
    row = cur.execute(
        "SELECT id FROM memory_documents WHERE user_id = ? AND agent_id IS NULL AND path = ?",
        (owner_id, path),
    ).fetchone()
    return None if row is None else str(row[0])


def _insert_chunks(
    cur,
    document_id: str,
    texts: list[str],
    vectors: list[list[float]] | None,
    counts: dict[str, int],
    index_dimension: int | None,
    warnings: list[str] | None,
) -> None:
    """Write one chunk per text; ``vectors`` is None when nothing was embedded."""
    for index, text in enumerate(texts):
        vector = vectors[index] if vectors else None
        blob = _vector_blob(vector, index_dimension, warnings)
        cur.execute(
            "INSERT OR IGNORE INTO memory_chunks (id, document_id, chunk_index, content, "
            "embedding) VALUES (?, ?, ?, ?, ?)",
            (str(uuid.uuid4()), document_id, index, text, blob),
        )
        counts["chunks"] += 1
        if blob is not None:
            counts["embedded_chunks"] += 1


def _vector_blob(
    vector: list[float] | None, index_dimension: int | None, warnings: list[str] | None
) -> bytes | None:
    """Encode a vector, or leave the chunk unembedded for the runtime backfill.

    A vector whose dimension differs from the index would be rejected by
    ``libsql_vector_idx`` and abort the whole transaction, so it is dropped
    with a warning instead — the state the runtime's own backfill understands.
    """
    if not vector:
        return None
    if index_dimension is not None and len(vector) != index_dimension:
        if warnings is not None:
            warnings.append(
                f"chunk left unembedded: vector has {len(vector)} dimensions, the tenant's "
                f"vector index expects {index_dimension}"
            )
        return None
    return f32_blob(vector)


def _embed_chunks(
    settings: EmbeddingSettings | None, texts: list[str], warnings: list[str] | None
) -> list[list[float]] | None:
    if settings is None or not settings.usable:
        return None
    try:
        return embed_batch(settings, texts)
    except EmbeddingError as exc:
        if warnings is not None:
            warnings.append(f"chunks left unembedded: {exc}")
        return None


# --------------------------------------------------------------------------- #
# conversations + messages
# --------------------------------------------------------------------------- #


def _write_conversation(cur, owner_id: str, conv: MappedConversation) -> None:
    cur.execute(
        "INSERT INTO conversations (id, channel, user_id, thread_id, started_at, "
        "last_activity, metadata) VALUES (?, ?, ?, ?, ?, ?, ?) "
        "ON CONFLICT (id) DO UPDATE SET channel = excluded.channel, "
        "user_id = excluded.user_id, thread_id = excluded.thread_id, "
        "started_at = excluded.started_at, last_activity = excluded.last_activity, "
        "metadata = excluded.metadata",
        (
            conv.id,
            conv.channel,
            owner_id,
            conv.thread_id,
            _fmt_ts(conv.started_at),
            _fmt_ts(conv.last_activity),
            json.dumps(conv.metadata),
        ),
    )
    _write_messages(cur, conv)


def _write_messages(cur, conv: MappedConversation) -> None:
    """Upsert in source order, then delete the rows the transcript fold consumed.

    Insertion order is rowid order, and libSQL reads messages by
    ``(created_at, rowid)`` — there is no ``write_order`` column to repair, so
    writing in source order is the ordering.
    """
    for msg in conv.messages:
        cur.execute(
            "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at) "
            "VALUES (?, ?, ?, ?, ?) ON CONFLICT (id) DO UPDATE SET role = excluded.role, "
            "content = excluded.content, created_at = excluded.created_at, "
            "conversation_id = excluded.conversation_id",
            (msg.id, msg.conversation_id, msg.role, msg.content, _fmt_ts(msg.created_at)),
        )
    retired = _retired_row_ids(conv)
    for row_id in retired:
        cur.execute(
            "DELETE FROM conversation_messages WHERE id = ? AND conversation_id = ?",
            (row_id, conv.id),
        )


def _retired_row_ids(conv: MappedConversation) -> list[str]:
    """Rows the transcript fold consumed, identified by the mapper's own ids."""
    from hermes_kawarimi.mapper import message_row_id

    session_id = conv.metadata.get("hermes_session_id")
    if not session_id:
        return []
    return [message_row_id(session_id, mid) for mid in conv.retired_message_ids]


# --------------------------------------------------------------------------- #
# settings, jobs, secrets
# --------------------------------------------------------------------------- #


def _write_settings(cur, owner_id: str, mapped: MappedAgent) -> None:
    for setting in mapped.settings:
        cur.execute(
            "INSERT INTO settings (user_id, key, value) VALUES (?, ?, ?) "
            "ON CONFLICT (user_id, key) DO UPDATE SET value = excluded.value, "
            "updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
            (owner_id, setting.key, json.dumps(setting.value)),
        )


def _write_jobs(cur, owner_id: str, mapped: MappedAgent) -> None:
    for job in mapped.jobs:
        cur.execute(
            "INSERT INTO agent_jobs (id, title, description, category, status, source, user_id, "
            "job_mode, estimated_time_secs, repair_attempts, success, failure_reason, "
            "created_at, started_at, completed_at) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) "
            "ON CONFLICT (id) DO UPDATE SET title = excluded.title, "
            "description = excluded.description, category = excluded.category, "
            "status = excluded.status, user_id = excluded.user_id, "
            "estimated_time_secs = excluded.estimated_time_secs, "
            "repair_attempts = excluded.repair_attempts, success = excluded.success, "
            "failure_reason = excluded.failure_reason, created_at = excluded.created_at, "
            "started_at = excluded.started_at, completed_at = excluded.completed_at",
            (
                job.id,
                job.title,
                job.description,
                job.category,
                job.status,
                job.source,
                owner_id,
                job.job_mode,
                job.estimated_time_secs,
                job.repair_attempts,
                None if job.success is None else int(job.success),
                job.failure_reason,
                _fmt_ts(job.created_at),
                _fmt_opt_ts(job.started_at),
                _fmt_opt_ts(job.completed_at),
            ),
        )
        # The trail is a projection of the source board: replace, never append.
        cur.execute("DELETE FROM job_events WHERE job_id = ?", (job.id,))
        for event in job.events:
            cur.execute(
                "INSERT INTO job_events (job_id, event_type, data, created_at) "
                "VALUES (?, ?, ?, COALESCE(?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')))",
                (job.id, event.event_type, json.dumps(event.data), _fmt_opt_ts(event.created_at)),
            )


def insert_secrets(
    path: Path, master_key_hex: str, owner_id: str, mapped: MappedAgent
) -> tuple[int, list[str]]:
    """Encrypt and upsert every secret; return (stored, warnings).

    Uses ``secrets_ops`` crypto so the ciphertext matches the Rust runtime
    exactly; only the INSERT is dialect-specific.
    """
    from lunarwing_mt_onboard import secrets_ops

    stored = 0
    warnings: list[str] = []
    conn = _connect(path)
    try:
        cur = conn.cursor()
        for secret in mapped.secrets:
            error = secrets_ops.validate_secret_name(secret.name)
            if error:
                warnings.append(f"secret '{secret.name}' not stored: {error}")
                continue
            try:
                encrypted, salt = secrets_ops.encrypt(
                    master_key_hex.encode("utf-8"), secret.value.encode("utf-8")
                )
                now = _fmt_ts(datetime.now(timezone.utc))
                cur.execute(
                    "INSERT INTO secrets (id, user_id, name, encrypted_value, key_salt, "
                    "provider, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) "
                    "ON CONFLICT (user_id, name) DO UPDATE SET "
                    "encrypted_value = excluded.encrypted_value, key_salt = excluded.key_salt, "
                    "provider = excluded.provider, updated_at = excluded.updated_at",
                    (
                        str(uuid.uuid4()),
                        owner_id,
                        secret.name.lower(),
                        encrypted,
                        salt,
                        secret.provider,
                        now,
                        now,
                    ),
                )
                stored += 1
            except Exception as exc:  # crypto / driver errors
                warnings.append(f"secret '{secret.name}' not stored: {exc}")
        conn.commit()
    finally:
        conn.close()
    return stored, warnings


# --------------------------------------------------------------------------- #
# replica verification
# --------------------------------------------------------------------------- #


@dataclass
class ReplicaReport:
    """How an independent replica differs from the primary it was synced from."""

    differences: list[str] = field(default_factory=list)

    @property
    def in_sync(self) -> bool:
        return not self.differences


def compare_replica(primary: Path, replica: Path) -> ReplicaReport:
    """Compare a freshly synchronized replica with the committed primary.

    The backend exposes no sync primitive the importer can drive, so replica
    visibility is verified out of band: read both databases and compare row
    counts plus, per document, the chunk ids and content. Comparing ids and
    content (rather than only counts) is what catches an update that keeps the
    same ids.
    """
    report = ReplicaReport()
    left = _connect(primary)
    try:
        right = _connect(replica)
        try:
            for table in COMPARED_TABLES:
                _compare_counts(left, right, table, report)
            _compare_chunks(left, right, report)
        finally:
            right.close()
    finally:
        left.close()
    return report


def _compare_counts(left, right, table: str, report: ReplicaReport) -> None:
    try:
        expected = left.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0]
        actual = right.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0]
    except Exception as exc:  # a table the replica has not migrated yet
        report.differences.append(f"{table}: cannot compare ({exc})")
        return
    if int(expected) != int(actual):
        report.differences.append(f"{table}: primary has {expected} rows, replica has {actual}")


def _compare_chunks(left, right, report: ReplicaReport) -> None:
    """Per document: the ordered (chunk id, content) pairs must be identical."""
    query = (
        "SELECT d.path, c.id, c.content FROM memory_chunks c "
        "JOIN memory_documents d ON d.id = c.document_id "
        "ORDER BY d.path, c.chunk_index, c.id"
    )
    try:
        expected = left.execute(query).fetchall()
        actual = right.execute(query).fetchall()
    except Exception as exc:
        report.differences.append(f"memory_chunks: cannot compare ({exc})")
        return
    if len(expected) != len(actual):
        report.differences.append(
            f"memory_chunks: primary has {len(expected)} chunk rows, replica has {len(actual)}"
        )
    for index, (want, got) in enumerate(zip(expected, actual)):
        if tuple(want) != tuple(got):
            report.differences.append(
                f"memory_chunks[{index}] ({want[0]}): primary {want[1:]} != replica {got[1:]}"
            )


def _fmt_ts(value: datetime) -> str:
    """RFC 3339 with milliseconds and a ``Z`` suffix, matching ``fmt_ts``."""
    moment = value.astimezone(timezone.utc)
    return moment.strftime("%Y-%m-%dT%H:%M:%S.") + f"{moment.microsecond // 1000:03d}Z"


def _fmt_opt_ts(value: datetime | None) -> str | None:
    return None if value is None else _fmt_ts(value)
