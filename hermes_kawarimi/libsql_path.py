"""The managed libSQL import path: what it needs, and why it is still refused.

The importer supports PostgreSQL only. This module reports the outstanding
prerequisites and any differences between the importer's embedding settings
and the libSQL migration.

Three independent prerequisites gate a managed libSQL import:

1. **Provisioning.** ``mt-admin`` has no backend choice. ``06-env-generation.sh``
   renders ``DATABASE_BACKEND=postgres`` and a PostgreSQL ``DATABASE_URL``
   unconditionally, and the only database lifecycle verbs (``start-pg`` /
   ``stop-pg``) are PostgreSQL-only, so no managed tenant can be created with a
   libSQL backend.
2. **Vector-index-compatible writes — closed.** With embeddings enabled, the
   runtime sets up ``idx_memory_chunks_embedding`` over
   ``libsql_vector_idx(embedding)`` with an ``F32_BLOB(N)`` column during
   ``run_migrations()``, and the index checks vector dimensions on insert.
   ``hermes_kawarimi.libsql_store`` now writes through the ``libsql`` driver
   (declared and pinned for CI), which maintains that index, and binds exactly
   ``N * 4`` little-endian f32 bytes; a vector of the wrong dimension is left
   NULL for the runtime backfill instead of aborting the import.
3. **Replica verification.** With the non-default ``libsql-remote-replica``
   feature (WI#331), the driver delegates writes to the primary. The database
   handle returned by ``LibSqlBackend::shared_db()`` can pull frames from it.
   ``libsql_store.compare_replica`` compares a freshly synchronized replica
   with the committed primary (counts plus per-document chunk ids and content),
   but a replica tenant still has to be written through its primary, which no
   importer path does yet.

Nothing here writes to a database. It classifies a tenant env and reports the
blocking conditions, which keeps unsupported imports fail-closed.
"""

from __future__ import annotations

import sys
from dataclasses import dataclass, field

from hermes_kawarimi import embeddings as embeddings_module

# ic/src/db/libsql/workspace.rs resolves a positive usize first, then
# ensure_vector_index checks the separate index size limit.
RUNTIME_TRUE = ("true", "1")
_USIZE_MAX = 2 * sys.maxsize + 1
MAX_INDEX_DIMENSION = 65_536

# The runtime's dimension fallback chain is EMBEDDING_DIMENSION (only when it
# parses and is > 0), then default_dimension_for_model(EMBEDDING_MODEL).
# ic/src/config/embeddings.rs::default_dimension_for_model is mirrored by
# hermes_kawarimi.embeddings.default_dimension_for_model.
DEFAULT_MODEL = "text-embedding-3-small"

POSTGRES = "postgres"
LIBSQL_LOCAL = "libsql-local"
LIBSQL_REMOTE = "libsql-remote"
UNKNOWN = "unknown"

# ic/src/config/database.rs::DatabaseBackend::from_str. The importer accepts
# only the canonical "postgres" spelling: widening it to the runtime's other
# aliases would populate a tenant whose dialect handling has never been
# exercised, so anything else stays refused.
_RUNTIME_POSTGRES = ("postgres", "postgresql", "pg")
_RUNTIME_LIBSQL = ("libsql", "turso", "sqlite")

# Prerequisites shared by local and replicated libSQL tenants.
PROVISION_GAPS = (
    (
        "mt-admin has no backend option: ic/scripts/mt-admin-lib/06-env-generation.sh "
        "renders DATABASE_BACKEND=postgres and a PostgreSQL DATABASE_URL for every tenant"
    ),
    "mt-admin needs a libSQL equivalent of the start-pg / stop-pg populate window",
    "mt-admin needs to render LIBSQL_PATH / LIBSQL_URL and deliver LIBSQL_AUTH_TOKEN securely",
)

WRITE_GAPS = (
    (
        "the writers are PostgreSQL-dialect only: loader._populate and "
        "loader._insert_secrets depend on psycopg2, so the managed --apply path "
        "still reaches libsql_store.populate only through a deliberate operator step"
    ),
    (
        "libSQL has no conversation_messages.write_order column; "
        "libsql_store writes messages in source order and breaks timestamp ties "
        "with rowid instead of the PostgreSQL repair machinery"
    ),
    (
        "a remote replica must be written through its primary: the importer writes "
        "the local file, and sync() on LibSqlBackend::shared_db() only pulls frames"
    ),
)


@dataclass
class Assessment:
    """Why one tenant env can or cannot be populated."""

    backend: str
    vector_dimension: int | None = None
    gaps: list[str] = field(default_factory=list)
    parity_errors: list[str] = field(default_factory=list)

    @property
    def supported(self) -> bool:
        # Parity is a libSQL concern only: PostgreSQL's V9 migration left
        # ``embedding`` as an unconstrained ``vector`` and dropped the HNSW
        # index, so a PostgreSQL tenant accepts any dimension the importer
        # writes and must keep importing exactly as it does today.
        return self.backend == POSTGRES

    @property
    def refusal(self) -> str | None:
        """A single operator-facing reason, or None when the env is supported."""
        if self.supported:
            return None
        parts = [
            f"managed imports require DATABASE_BACKEND={POSTGRES}; refusing to populate"
        ]
        if self.backend == LIBSQL_REMOTE:
            parts.append("libSQL remote replicas are unsupported")
        elif self.backend == LIBSQL_LOCAL:
            parts.append("libSQL tenants are unsupported")
        elif self.backend == UNKNOWN:
            aliases = ", ".join((*_RUNTIME_POSTGRES, *_RUNTIME_LIBSQL))
            parts.append(
                "DATABASE_BACKEND is not the canonical 'postgres' the importer "
                f"populates (the runtime parses: {aliases})"
            )
        parts.extend(self.parity_errors)
        if self.gaps:
            parts.append(
                f"{len(self.gaps)} prerequisite(s) still open (see hermes_kawarimi/README.md)"
            )
        return "; ".join(parts)


def classify(env: dict[str, str]) -> str:
    """Which backend the tenant env selects.

    Deliberately stricter than the runtime's parser: only the canonical
    ``postgres`` spelling is accepted, so an alias or an unparseable value is
    reported as unsupported rather than silently populated.
    """
    if env.get("LIBSQL_URL", "").strip():
        # A replica URL is refused even on a PostgreSQL env: it is never guessed.
        return LIBSQL_REMOTE
    backend = env.get("DATABASE_BACKEND", POSTGRES).strip().lower()
    if backend == POSTGRES:
        return POSTGRES
    if backend in _RUNTIME_LIBSQL:
        return LIBSQL_LOCAL
    return UNKNOWN


def _positive_usize(raw: str) -> int | None:
    """Match Rust's positive ``str::parse::<usize>()`` values on this host."""
    value = 0
    for digit in raw.removeprefix("+"):
        if not "0" <= digit <= "9":
            return None
        value = value * 10 + int(digit)
        if value > _USIZE_MAX:
            return None
    return value or None


def vector_index_dimension(env: dict[str, str]) -> int | None:
    """The dimension passed to ``ensure_vector_index()``, before its range check.

    Mirrors ``ic/src/db/libsql/workspace.rs::resolve_embedding_dimension``:
    embeddings must be enabled, an explicit positive ``EMBEDDING_DIMENSION``
    wins, otherwise the model's default dimension applies. ``None`` means the
    migration skips index setup. Rust reads the raw values without trimming.
    """
    enabled = env.get("EMBEDDING_ENABLED", "")
    if enabled.lower() not in RUNTIME_TRUE:
        return None
    explicit = _positive_usize(env.get("EMBEDDING_DIMENSION", ""))
    if explicit is not None:
        return explicit
    model = env.get("EMBEDDING_MODEL", DEFAULT_MODEL)
    return embeddings_module.default_dimension_for_model(model)


def parity_errors(env: dict[str, str]) -> list[str]:
    """Compare the importer settings with libSQL migration and index setup."""
    importer = embeddings_module.settings_from_env(env)
    runtime_dim = vector_index_dimension(env)
    errors = []
    if runtime_dim is None:
        if importer.enabled:
            errors.append(
                f"EMBEDDING_ENABLED={env['EMBEDDING_ENABLED']!r} enables embeddings in "
                "the importer but the libSQL migration skips vector index setup "
                "(expected 'true' or '1' without surrounding whitespace)"
            )
    elif runtime_dim > MAX_INDEX_DIMENSION:
        errors.append(
            f"ensure_vector_index rejects dimension {runtime_dim} outside "
            f"1..={MAX_INDEX_DIMENSION}"
        )
    elif importer.dimension < 1:
        errors.append(
            f"EMBEDDING_DIMENSION={importer.dimension} is not positive: the importer "
            f"skips embedding while the migration uses the model default {runtime_dim}"
        )
    elif importer.dimension != runtime_dim:
        errors.append(
            f"vector index dimension {runtime_dim} does not match the importer's "
            f"{importer.dimension}; libsql_vector_idx rejects mismatched vectors on insert"
        )
    return errors


def replica_gaps(env: dict[str, str]) -> list[str]:
    """Extra prerequisites a remote replica needs beyond the local ones."""
    if not env.get("LIBSQL_URL", "").strip():
        return []
    gaps = [
        (
            "a remote replica requires the non-default cargo feature "
            "libsql-remote-replica (WI#331), which default builds do not compile in "
            "because the libsql 0.6.0 remote chain carries accepted RustSec advisories"
        ),
        (
            "the importer must delegate writes to the primary and independently compare "
            "a fresh replica with it after commit and restart; sync() and sync_until() "
            "on LibSqlBackend::shared_db() pull frames and cannot publish local file edits"
        ),
    ]
    if not env.get("LIBSQL_AUTH_TOKEN", "").strip():
        gaps.append(
            "LIBSQL_URL is set without LIBSQL_AUTH_TOKEN, which the runtime rejects"
        )
    return gaps


def assess(env: dict[str, str]) -> Assessment:
    """Classify *env* and collect every blocking condition."""
    backend = classify(env)
    if backend == POSTGRES:
        # A PostgreSQL tenant is supported; dimension parity is not a gate
        # there, so it is not computed and cannot change acceptance.
        return Assessment(backend=POSTGRES)
    gaps = [] if backend == UNKNOWN else [*PROVISION_GAPS, *WRITE_GAPS]
    gaps.extend(replica_gaps(env))
    return Assessment(
        backend=backend,
        vector_dimension=vector_index_dimension(env),
        gaps=gaps,
        parity_errors=parity_errors(env),
    )


def refusal(env: dict[str, str]) -> str | None:
    """The reason this env cannot be populated, or None when it can."""
    return assess(env).refusal
