"""Populate a libSQL tenant through the libSQL driver, maintaining the vector index.

LunarWing's libSQL backend (``ic/src/db/libsql_migrations.rs``) mirrors the
PostgreSQL schema with four differences that matter to a writer:

* timestamps are **TEXT** in ``%Y-%m-%dT%H:%M:%fZ`` form (``_fmt_ts``), not
  ``TIMESTAMPTZ``;
* ``metadata`` / ``value`` / ``data`` are **TEXT** JSON, not ``JSONB``;
* ``conversation_messages`` breaks timestamp ties by ``rowid``. Repairs use
  the same ordering rules as PostgreSQL, but rowids must be free table-wide;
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
from collections import defaultdict
from contextlib import closing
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
from hermes_kawarimi.message_order import misordered_messages, retired_row_ids
from hermes_kawarimi.model import MappedAgent, MappedConversation, MappedMemoryDoc, MappedMessage
from hermes_kawarimi.tool_transcript import TOOL_CALLS_ROLE, TOOL_ROLE

_SCHEMA_SENTINEL_TABLE = "memory_documents"
_SCHEMA_POLL_INTERVAL = 2.0

# ic/src/db/libsql/workspace.rs::ensure_vector_index records the active
# dimension in the reserved _migrations row version 0.
VECTOR_DIMENSION_ROW = 0
VECTOR_INDEX_NAME = "idx_memory_chunks_embedding"

# Compare counts for all of these tables. Keep secrets out of row comparisons.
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
# Only the tables whose rows are deliberately compared by a subset of columns
# are listed here; everything in ``_FULL_ROW_TABLES`` compares every column.
_COMPARED_FIELDS = {
    "agent_jobs": "id, user_id, source",
}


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
    """The tenant's database file, resolved the way ``DatabaseConfig`` does.

    Both values are read **raw**, like the daemon's: ``optional_env`` skips an
    empty string but never trims, so ``LIBSQL_PATH=" /srv/t/db "`` opens a
    differently-named file than the importer would write to if it trimmed.
    A padded value is used verbatim so the importer and the daemon agree.
    """
    explicit = env.get("LIBSQL_PATH") or ""
    if explicit:
        return Path(explicit)
    base = env.get("LUNARWING_BASE_DIR") or ""
    if not base:
        raise LibSqlStoreError(
            "libSQL tenant env has neither LIBSQL_PATH nor LUNARWING_BASE_DIR"
        )
    return Path(base) / "lunarwing.db"


def remote_replica_requested(env: dict[str, str]) -> bool:
    """True when the daemon would ask for a replica (``libsql_url.is_some()``).

    Any non-empty string counts, whitespace included: the runtime only skips an
    *empty* value, then rejects the pair without ``LIBSQL_AUTH_TOKEN``.
    """
    return bool(env.get("LIBSQL_URL") or "")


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
    """Write mapped data except secrets in one transaction.

    The final document at each path supplies both the stored row and its
    search projection. Source-derived history ids cannot change owners.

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
    docs = list({doc.path: doc for doc in mapped.memory_docs}.values())
    conn = _connect(path)
    try:
        cur = conn.cursor()
        dimension = vector_index_dimension(cur)
        _check_vector_index(cur, dimension, embeddings, require_indexed_vectors)
        dirty = _write_memory_docs(cur, owner_id, docs)
        for conv in mapped.conversations:
            _write_conversation(cur, owner_id, conv)
        _write_settings(cur, owner_id, mapped)
        _write_jobs(cur, owner_id, mapped)
        counts = _write_chunks(cur, dirty, embeddings, warnings, dimension)
        conn.commit()
    except Exception:
        conn.rollback()
        raise
    finally:
        conn.close()

    return {
        "memory_docs": len(docs),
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


def _write_memory_docs(
    cur, owner_id: str, docs: list[MappedMemoryDoc]
) -> list[tuple[str, MappedMemoryDoc]]:
    """Upsert each path once and return only the documents needing new chunks."""
    dirty = []
    for doc in docs:
        metadata = json.dumps({**doc.metadata, "kawarimi_index_version": 1})
        document_id = _insert_document(cur, owner_id, doc, metadata)
        if document_id is None:
            document_id = _invalidate_document(cur, owner_id, doc, metadata)
        if document_id is not None:
            dirty.append((document_id, doc))
    return dirty


def _insert_document(cur, owner_id: str, doc: MappedMemoryDoc, metadata: str) -> str | None:
    """Return the new document id, or None to check the existing scoped row.

    ``INSERT OR IGNORE`` is required: the uniqueness that matters is the
    expression index ``idx_memory_documents_unique_path(user_id,
    COALESCE(agent_id, ''), path)``, which a column-list ``ON CONFLICT`` cannot
    name — a NULL ``agent_id`` would raise ``UNIQUE constraint failed`` instead.
    """
    document_id = str(uuid.uuid4())
    cur.execute(
        "INSERT OR IGNORE INTO memory_documents "
        "(id, user_id, agent_id, path, content, metadata) VALUES (?, ?, NULL, ?, ?, ?)",
        (document_id, owner_id, doc.path, doc.content, metadata),
    )
    return document_id if _changes(cur) else None


def _invalidate_document(cur, owner_id: str, doc: MappedMemoryDoc, metadata: str) -> str | None:
    """Retire a changed or stale projection within the existing write transaction."""
    row = cur.execute(
        "SELECT id, indexed_at IS NOT NULL AND content IS ? AND metadata IS ? "
        "FROM memory_documents WHERE user_id = ? AND agent_id IS NULL AND path = ?",
        (doc.content, metadata, owner_id, doc.path),
    ).fetchone()
    if row is None:
        raise LibSqlStoreError("Document insert failed without a matching owner and path")
    document_id, unchanged = row
    if unchanged:
        # Earlier duplicate-path writes could stamp the first body's chunks as
        # current for the last body. Check text before trusting that marker.
        texts = chunk_document(doc.content) if is_search_indexable_path(doc.path) else []
        stored = cur.execute(
            "SELECT chunk_index, content FROM memory_chunks "
            "WHERE document_id = ? ORDER BY chunk_index",
            (document_id,),
        ).fetchall()
        if stored == list(enumerate(texts)):
            return None
    cur.execute(
        "UPDATE memory_documents SET content = ?, metadata = ?, "
        "updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), indexed_at = NULL WHERE id = ?",
        (doc.content, metadata, document_id),
    )
    cur.execute("DELETE FROM memory_chunks WHERE document_id = ?", (document_id,))
    return document_id


def _write_chunks(
    cur,
    dirty: list[tuple[str, MappedMemoryDoc]],
    embeddings: EmbeddingSettings | None,
    warnings: list[str] | None,
    index_dimension: int | None,
) -> dict[str, int]:
    """Rebuild chunks for the documents this run changed, then stamp them."""
    counts = {"chunks": 0, "embedded_chunks": 0}
    for document_id, doc in dirty:
        if not is_search_indexable_path(doc.path):
            continue
        texts = chunk_document(doc.content)
        if not texts:
            continue
        vectors = _embed_chunks(embeddings, texts, warnings)
        _insert_chunks(cur, document_id, texts, vectors, counts, index_dimension, warnings)
        # Same transaction as the chunks, mirroring replace_chunks: the
        # projection is current, so the runtime repair sweep must not re-chunk.
        cur.execute(
            "UPDATE memory_documents SET indexed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') "
            "WHERE id = ?",
            (document_id,),
        )
    return counts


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
            "INSERT INTO memory_chunks (id, document_id, chunk_index, content, "
            "embedding) VALUES (?, ?, ?, ?, ?)",
            (str(uuid.uuid4()), document_id, index, text, blob),
        )
        if _changes(cur) != 1:
            raise LibSqlStoreError("Cannot mark an incomplete chunk projection as indexed")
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
        "thread_id = excluded.thread_id, "
        "started_at = excluded.started_at, last_activity = excluded.last_activity, "
        "metadata = excluded.metadata WHERE conversations.user_id = excluded.user_id",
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
    if _changes(cur) != 1:
        raise LibSqlStoreError("Conversation id belongs to another owner")
    _write_messages(cur, conv)


def _write_messages(cur, conv: MappedConversation) -> None:
    """Snapshot native boundaries before upserts obscure which calls are new."""
    retired = set(retired_row_ids(conv))
    for row_id in retired:
        if cur.execute(
            "SELECT 1 FROM conversation_messages WHERE id = ? AND conversation_id <> ?",
            (row_id, conv.id),
        ).fetchone():
            raise LibSqlStoreError("Retired message belongs to another conversation")

    # Group at the stored millisecond precision, even for distinct source times.
    tool_times = {
        _fmt_ts(msg.created_at) for msg in conv.messages if msg.role in (TOOL_CALLS_ROLE, TOOL_ROLE)
    }
    prior = {}
    for timestamp in tool_times:
        rows = cur.execute(
            "SELECT id, rowid FROM conversation_messages "
            "WHERE conversation_id = ? AND created_at = ? ORDER BY rowid",
            (conv.id, timestamp),
        ).fetchall()
        prior[timestamp] = dict(rows)

    written = defaultdict(list)
    for msg in conv.messages:
        if msg.conversation_id != conv.id:
            raise LibSqlStoreError("Mapped message belongs to another conversation")
        timestamp = _fmt_ts(msg.created_at)
        rowid = _upsert_message(cur, msg, timestamp)
        if timestamp in prior:
            written[timestamp].append((msg, rowid))

    moves = []
    for timestamp, group in written.items():
        try:
            moves.extend(misordered_messages(group, prior[timestamp], retired))
        except RuntimeError as exc:
            raise LibSqlStoreError(f"Conversation {conv.id} at {timestamp}: {exc}") from exc

    for row_id in retired.union(msg.id for msg, _ in moves):
        cur.execute(
            "DELETE FROM conversation_messages WHERE id = ? AND conversation_id = ?",
            (row_id, conv.id),
        )
    for msg, rowid in moves:
        # A gap at this timestamp may belong to a different conversation or time.
        cur.execute(
            "INSERT INTO conversation_messages "
            "(rowid, id, conversation_id, role, content, created_at) "
            "VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (rowid) DO NOTHING",
            (rowid, msg.id, conv.id, msg.role, msg.content, _fmt_ts(msg.created_at)),
        )
        if _changes(cur) != 1:
            raise LibSqlStoreError("Cannot repair tied Hermes messages: rowid already in use")


def _upsert_message(cur, msg: MappedMessage, timestamp: str) -> int:
    rows = cur.execute(
        "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at) "
        "VALUES (?, ?, ?, ?, ?) ON CONFLICT (id) DO UPDATE SET role = excluded.role, "
        "content = excluded.content, created_at = excluded.created_at "
        "WHERE conversation_messages.conversation_id = excluded.conversation_id RETURNING rowid",
        (msg.id, msg.conversation_id, msg.role, msg.content, timestamp),
    ).fetchall()
    if not rows:
        raise LibSqlStoreError("Message id belongs to another conversation")
    return rows[0][0]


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
        if job.source != "hermes":
            raise LibSqlStoreError("Only Hermes jobs can be imported")
        cur.execute(
            "INSERT INTO agent_jobs (id, title, description, category, status, source, user_id, "
            "job_mode, estimated_time_secs, repair_attempts, success, failure_reason, "
            "created_at, started_at, completed_at) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) "
            "ON CONFLICT (id) DO UPDATE SET title = excluded.title, "
            "description = excluded.description, category = excluded.category, "
            "status = excluded.status, "
            "estimated_time_secs = excluded.estimated_time_secs, "
            "repair_attempts = excluded.repair_attempts, success = excluded.success, "
            "failure_reason = excluded.failure_reason, created_at = excluded.created_at, "
            "started_at = excluded.started_at, completed_at = excluded.completed_at "
            "WHERE agent_jobs.user_id = excluded.user_id AND agent_jobs.source = 'hermes'",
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
        if _changes(cur) != 1:
            raise LibSqlStoreError("Job id belongs to another owner or a non-Hermes job")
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
# local snapshot comparison
# --------------------------------------------------------------------------- #


@dataclass
class ReplicaReport:
    """Differences in selected fields of two local files."""

    differences: list[str] = field(default_factory=list)

    @property
    def matches(self) -> bool:
        """Only the compared fields match; synchronization and search are unverified."""
        return not self.differences


def compare_replica(primary: Path, replica: Path) -> ReplicaReport:
    """Compare two quiescent local snapshots, reporting counts and ids only.

    This cannot inspect the remote primary, establish replication progress,
    or exercise the runtime's scoped full-text and vector searches.
    """
    report = ReplicaReport()
    with closing(_connect(primary)) as left, closing(_connect(replica)) as right:
        for table in COMPARED_TABLES:
            _compare_table(left, right, table, report)
        try:
            expected = vector_index_present(left), vector_index_dimension(left)
            actual = vector_index_present(right), vector_index_dimension(right)
            if expected != actual:
                report.differences.append(f"{VECTOR_INDEX_NAME}: presence or dimension differs")
        except Exception:
            report.differences.append(f"{VECTOR_INDEX_NAME}: cannot compare")
    return report


# A message-text-only change must not compare equal, so every column of the
# tables that carry imported content is compared. Secrets stay out of row
# comparisons; their counts and the settings key/value pairs are enough.
_FULL_ROW_TABLES = frozenset(
    {
        "memory_documents",
        "memory_chunks",
        "conversations",
        "conversation_messages",
        "settings",
        "job_events",
    }
)


def _compare_table(left, right, table: str, report: ReplicaReport) -> None:
    """Stream selected columns in id order and report the first mismatch per table."""
    try:
        expected = left.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0]
        actual = right.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0]
        if expected != actual:
            report.differences.append(f"{table}: primary has {expected} rows, replica has {actual}")
            return
        if table in _FULL_ROW_TABLES:
            _compare_full_rows(left, right, table, report)
            return
        fields = _COMPARED_FIELDS.get(table)
        if fields is None:
            return
        query = f"SELECT {fields} FROM {table} ORDER BY id"
        primary_rows = iter(left.execute(query).fetchone, None)
        replica_rows = iter(right.execute(query).fetchone, None)
        for want, got in zip(primary_rows, replica_rows, strict=True):
            if want != got:
                report.differences.append(
                    f"{table}: mismatch at primary id {want[0]}, replica id {got[0]}"
                )
                return
    except Exception:
        # Even driver errors can contain values from a failed query.
        report.differences.append(f"{table}: cannot compare")


def _compare_full_rows(left, right, table: str, report: ReplicaReport) -> None:
    """Compare every column of *table*, so a text-only change is a difference.

    Only identifiers are reported: the compared values can be memory text, and
    the report is operator-facing output.
    """
    columns = [
        row[0]
        for row in left.execute(f"SELECT name FROM pragma_table_info('{table}')").fetchall()
    ]
    if not columns:
        report.differences.append(f"{table}: cannot compare")
        return
    selected = ", ".join(columns)
    # ``settings`` has a composite primary key and no ``id`` column, so order
    # it by its own key columns; every other full-row table has ``id``.
    order = "id" if "id" in columns else ", ".join(columns[:2])
    query = f"SELECT {selected} FROM {table} ORDER BY {order}"
    primary_rows = iter(left.execute(query).fetchone, None)
    replica_rows = iter(right.execute(query).fetchone, None)
    for want, got in zip(primary_rows, replica_rows, strict=True):
        if want != got:
            identifier = want[columns.index("id")] if "id" in columns else want[0]
            report.differences.append(
                f"{table}: mismatch at primary id {identifier} (compared {len(columns)} columns)"
            )
            return


def _fmt_ts(value: datetime) -> str:
    """RFC 3339 with milliseconds and a ``Z`` suffix, matching ``fmt_ts``."""
    moment = value.astimezone(timezone.utc)
    return moment.strftime("%Y-%m-%dT%H:%M:%S.") + f"{moment.microsecond // 1000:03d}Z"


def _fmt_opt_ts(value: datetime | None) -> str | None:
    return None if value is None else _fmt_ts(value)
