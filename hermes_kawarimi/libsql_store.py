"""Populate a libSQL tenant: the same rows, in SQLite's dialect.

LunarWing's libSQL backend (``ic/src/db/libsql_migrations.rs``) mirrors the
PostgreSQL schema with three differences that matter to a writer:

* timestamps are **TEXT** in ``%Y-%m-%dT%H:%M:%fZ`` form (``fmt_ts``), not
  ``TIMESTAMPTZ``;
* ``metadata`` / ``value`` / ``data`` are **TEXT** JSON, not ``JSONB``;
* ``conversation_messages`` has no ``write_order`` identity column, so message
  order is insertion order (rowid) and the PostgreSQL tie-repair machinery does
  not apply — rows are written in source order and retired rows are deleted by
  id.

The local file is SQLite-compatible, so the standard ``sqlite3`` module reads
and writes it; no libSQL driver is needed for a local or embedded-replica
tenant. A remote replica (``LIBSQL_URL``) is written at its local path — the
daemon syncs it — which requires a daemon built with the
``libsql-remote-replica`` feature, so that is checked and reported rather than
assumed.
"""

from __future__ import annotations

import json
import sqlite3
import time
import uuid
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


def resolve_path(env: dict[str, str]) -> Path:
    """The tenant's database file, resolved the way ``DatabaseConfig`` does."""
    explicit = (env.get("LIBSQL_PATH") or "").strip()
    if explicit:
        return Path(explicit)
    base = (env.get("LUNARWING_BASE_DIR") or "").strip()
    if not base:
        raise ValueError("libsql tenant env has neither LIBSQL_PATH nor LUNARWING_BASE_DIR")
    return Path(base) / "lunarwing.db"


def remote_replica_requested(env: dict[str, str]) -> bool:
    return bool((env.get("LIBSQL_URL") or "").strip())


def wait_for_schema(path: Path, wait_seconds: int) -> None:
    """Poll until the daemon's first boot has created the schema."""
    deadline = time.monotonic() + wait_seconds
    last_error: str = ""
    while time.monotonic() < deadline:
        if path.is_file():
            try:
                conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
                try:
                    row = conn.execute(
                        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?",
                        (_SCHEMA_SENTINEL_TABLE,),
                    ).fetchone()
                finally:
                    conn.close()
                if row:
                    return
            except sqlite3.Error as exc:
                last_error = str(exc)
        time.sleep(_SCHEMA_POLL_INTERVAL)
    raise TimeoutError(
        f"schema table '{_SCHEMA_SENTINEL_TABLE}' did not appear in {path} within "
        f"{wait_seconds}s after start-tenant" + (f" (last error: {last_error})" if last_error else "")
    )


def populate(
    path: Path,
    owner_id: str,
    mapped: MappedAgent,
    *,
    embeddings: EmbeddingSettings | None = None,
    warnings: list[str] | None = None,
) -> dict[str, int]:
    """Write every mapped row into the libSQL database in one transaction."""
    conn = sqlite3.connect(str(path))
    try:
        cur = conn.cursor()
        dirty = _write_memory_docs(cur, owner_id, mapped.memory_docs)
        for conv in mapped.conversations:
            _write_conversation(cur, owner_id, conv)
        for setting in mapped.settings:
            cur.execute(
                "INSERT INTO settings (user_id, key, value) VALUES (?, ?, ?) "
                "ON CONFLICT (user_id, key) DO UPDATE SET value = excluded.value, "
                "updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
                (owner_id, setting.key, json.dumps(setting.value)),
            )
        _write_jobs(cur, owner_id, mapped)
        counts = _write_chunks(cur, owner_id, mapped.memory_docs, dirty, embeddings, warnings)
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
    conn = sqlite3.connect(str(path))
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
            except Exception as exc:  # crypto / sqlite errors
                warnings.append(f"secret '{secret.name}' not stored: {exc}")
        conn.commit()
    finally:
        conn.close()
    return stored, warnings


# --------------------------------------------------------------------------- #
# memory documents + chunks
# --------------------------------------------------------------------------- #


def _write_memory_docs(
    cur: sqlite3.Cursor, owner_id: str, docs: list[MappedMemoryDoc]
) -> list[str]:
    """Upsert every document; return the paths whose projection is now stale."""
    dirty: list[str] = []
    for doc in docs:
        metadata = json.dumps({**doc.metadata, "kawarimi_index_version": 1})
        # Same invalidation rule as the PostgreSQL path (WI#1251): a changed,
        # unversioned or unindexed row clears the marker and retires its chunks;
        # an identical versioned indexed row keeps the projection it has.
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
        if cur.rowcount == 0:
            # INSERT OR IGNORE: the uniqueness that matters here is the
            # expression index on (user_id, COALESCE(agent_id, ''), path),
            # which a column-list ON CONFLICT cannot name.
            cur.execute(
                "INSERT OR IGNORE INTO memory_documents "
                "(id, user_id, agent_id, path, content, metadata) VALUES (?, ?, NULL, ?, ?, ?)",
                (str(uuid.uuid4()), owner_id, doc.path, doc.content, metadata),
            )
            if cur.rowcount:
                dirty.append(doc.path)
        else:
            cur.execute(
                "DELETE FROM memory_chunks WHERE document_id IN ("
                "SELECT id FROM memory_documents "
                "WHERE user_id = ? AND agent_id IS NULL AND path = ?)",
                (owner_id, doc.path),
            )
            dirty.append(doc.path)
    return dirty


def _write_chunks(
    cur: sqlite3.Cursor,
    owner_id: str,
    docs: list[MappedMemoryDoc],
    dirty: list[str],
    embeddings: EmbeddingSettings | None,
    warnings: list[str] | None,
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
        _insert_chunks(cur, document_id, texts, vectors, counts)
        # Same transaction as the chunks, mirroring replace_chunks: the
        # projection is current, so the runtime repair sweep must not re-chunk.
        cur.execute(
            "UPDATE memory_documents SET indexed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') "
            "WHERE user_id = ? AND agent_id IS NULL AND path = ?",
            (owner_id, doc.path),
        )
    return counts


def _document_id(cur: sqlite3.Cursor, owner_id: str, path: str) -> str | None:
    row = cur.execute(
        "SELECT id FROM memory_documents WHERE user_id = ? AND agent_id IS NULL AND path = ?",
        (owner_id, path),
    ).fetchone()
    return None if row is None else str(row[0])


def _insert_chunks(
    cur: sqlite3.Cursor,
    document_id: str,
    texts: list[str],
    vectors: list[list[float]] | None,
    counts: dict[str, int],
) -> None:
    """Write one chunk per text; ``vectors`` is None when nothing was embedded."""
    for index, text in enumerate(texts):
        vector = vectors[index] if vectors else None
        cur.execute(
            "INSERT OR IGNORE INTO memory_chunks (id, document_id, chunk_index, content, "
            "embedding) VALUES (?, ?, ?, ?, ?)",
            (
                str(uuid.uuid4()),
                document_id,
                index,
                text,
                _f32_blob(vector) if vector else None,
            ),
        )
        counts["chunks"] += 1
        if vector:
            counts["embedded_chunks"] += 1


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


def _f32_blob(vector: list[float]) -> bytes:
    """Little-endian f32 bytes, matching ``insert_chunk`` in the runtime."""
    import struct

    return struct.pack(f"<{len(vector)}f", *vector)


# --------------------------------------------------------------------------- #
# conversations + messages
# --------------------------------------------------------------------------- #


def _write_conversation(
    cur: sqlite3.Cursor, owner_id: str, conv: MappedConversation
) -> None:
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
    # Insertion order is rowid order, and libSQL reads messages by
    # (created_at, rowid) — so writing in source order is the ordering.
    for msg in conv.messages:
        cur.execute(
            "INSERT INTO conversation_messages (id, conversation_id, role, content, created_at) "
            "VALUES (?, ?, ?, ?, ?) ON CONFLICT (id) DO UPDATE SET role = excluded.role, "
            "content = excluded.content, created_at = excluded.created_at, "
            "conversation_id = excluded.conversation_id",
            (msg.id, msg.conversation_id, msg.role, msg.content, _fmt_ts(msg.created_at)),
        )

    retired = _retired_row_ids(conv)
    if retired:
        cur.executemany(
            "DELETE FROM conversation_messages WHERE id = ? AND conversation_id = ?",
            [(row_id, conv.id) for row_id in retired],
        )


def _retired_row_ids(conv: MappedConversation) -> list[str]:
    """Rows the transcript fold consumed, identified by the mapper's own ids."""
    from hermes_kawarimi.mapper import message_row_id

    session_id = conv.metadata.get("hermes_session_id")
    if not session_id:
        return []
    return [message_row_id(session_id, mid) for mid in conv.retired_message_ids]


# --------------------------------------------------------------------------- #
# agent_jobs + job_events
# --------------------------------------------------------------------------- #


def _write_jobs(cur: sqlite3.Cursor, owner_id: str, mapped: MappedAgent) -> None:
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


def _fmt_ts(value: datetime) -> str:
    """RFC 3339 with milliseconds and a ``Z`` suffix, matching ``fmt_ts``."""
    return value.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.") + (
        f"{value.microsecond // 1000:03d}Z"
    )


def _fmt_opt_ts(value: datetime | None) -> str | None:
    return None if value is None else _fmt_ts(value)
