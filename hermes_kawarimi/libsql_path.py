"""The managed libSQL import path: what it needs, and why it is still refused.

The importer supports PostgreSQL only. This module is the single place that
decides *why* a libSQL tenant cannot be populated yet, so the refusal is
traceable instead of a bare ``DATABASE_BACKEND=postgres`` string, and so the
gap list shrinks automatically as the prerequisites land.

Three independent prerequisites gate a managed libSQL import:

1. **Provisioning.** ``mt-admin`` has no backend choice. ``06-env-generation.sh``
   renders ``DATABASE_BACKEND=postgres`` and a PostgreSQL ``DATABASE_URL``
   unconditionally, and the only database lifecycle verbs (``start-pg`` /
   ``stop-pg``) are PostgreSQL-only, so no managed tenant can be created with a
   libSQL backend.
2. **Vector-index-compatible writes.** The runtime creates
   ``idx_memory_chunks_embedding`` over ``libsql_vector_idx(embedding)`` with an
   ``F32_BLOB(N)`` column during ``run_migrations()``. A writer must bind
   exactly ``N * 4`` little-endian f32 bytes through a libSQL engine; Python's
   standard ``sqlite3`` driver does not provide ``libsql_vector_idx()`` and
   cannot maintain that index.
3. **Replica verification.** A remote replica needs the non-default
   ``libsql-remote-replica`` cargo feature (WI#331) and a sync primitive. The
   backend exposes no sync call, so synchronization cannot be verified from the
   daemon side.

Nothing here writes to a database. It classifies a tenant env and reports the
blocking conditions, which keeps unsupported imports fail-closed.
"""

from __future__ import annotations

from dataclasses import dataclass, field

from hermes_kawarimi import embeddings as embeddings_module

# The runtime treats only these as "enabled" (ic/src/db/libsql/workspace.rs
# resolve_embedding_dimension). The importer's own _bool is looser, so an
# operator value such as "yes" would embed chunks against a tenant whose vector
# index was never created.
RUNTIME_TRUE = ("true", "1")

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

# Static, verified gaps. Each names the file that has to change.
PROVISION_GAPS = (
    "mt-admin has no backend option: ic/scripts/mt-admin-lib/06-env-generation.sh "
    "renders DATABASE_BACKEND=postgres and a PostgreSQL DATABASE_URL for every tenant",
    "mt-admin's only database lifecycle verbs (start-pg / stop-pg) are "
    "PostgreSQL-only, so the populate window cannot be reached for a libSQL tenant",
    "no libSQL tenant env (LIBSQL_PATH / LIBSQL_URL / LIBSQL_AUTH_TOKEN) is "
    "rendered, and no secret-bearing token path exists for it",
)

WRITE_GAPS = (
    "the populate path is psycopg2-only (loader._populate, loader._insert_secrets "
    "via lunarwing_mt_onboard.secrets_ops.insert_secret)",
    "no libSQL driver is declared in hermes_kawarimi/requirements.txt, and "
    "Python's standard sqlite3 cannot maintain libsql_vector_idx()",
    "PostgreSQL-only SQL in the writers: %s placeholders, ON CONFLICT DO UPDATE, "
    "IS DISTINCT FROM, ::vector casts, NOW(), to_regclass, id::text, "
    "= ANY(%s::timestamptz[]), FOR UPDATE and RETURNING write_order",
    "libSQL has no conversation_messages.write_order column (migration 29 only "
    "adds an index; the tie-breaker is the implicit rowid), so the message "
    "reconciliation in loader._write_messages needs its own dialect",
    "libSQL memory_documents uniqueness is the expression index "
    "idx_memory_documents_unique_path(user_id, COALESCE(agent_id, ''), path), "
    "which ON CONFLICT (user_id, agent_id, path) does not match",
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
        parts = [f"managed imports require DATABASE_BACKEND={POSTGRES}; refusing to populate"]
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


def vector_index_dimension(env: dict[str, str]) -> int | None:
    """The dimension the runtime's ``ensure_vector_index()`` would use.

    Mirrors ``ic/src/db/libsql/workspace.rs::resolve_embedding_dimension``:
    embeddings must be enabled, an explicit positive ``EMBEDDING_DIMENSION``
    wins, otherwise the model's default dimension applies. ``None`` means the
    runtime creates no vector index at all.
    """
    enabled = env.get("EMBEDDING_ENABLED", "").strip()
    if enabled.lower() not in RUNTIME_TRUE:
        return None
    explicit = env.get("EMBEDDING_DIMENSION", "").strip()
    if explicit:
        try:
            parsed = int(explicit)
        except ValueError:
            parsed = 0
        if parsed > 0:
            return parsed
    model = env.get("EMBEDDING_MODEL", "").strip() or DEFAULT_MODEL
    return embeddings_module.default_dimension_for_model(model)


def parity_errors(env: dict[str, str]) -> list[str]:
    """Env values the runtime and the importer would read differently."""
    errors: list[str] = []
    raw_enabled = env.get("EMBEDDING_ENABLED", "").strip()
    if raw_enabled and raw_enabled.lower() not in RUNTIME_TRUE:
        errors.append(
            f"EMBEDDING_ENABLED={raw_enabled!r} is not a runtime truthy value "
            "(the runtime accepts only 'true'/'1'), so the importer would embed "
            "chunks against a vector index that is never created"
        )
    raw_dimension = env.get("EMBEDDING_DIMENSION", "").strip()
    if raw_dimension:
        try:
            parsed = int(raw_dimension)
        except ValueError:
            parsed = 1  # unparseable: both sides fall back to the model default
        if parsed < 1:
            errors.append(
                f"EMBEDDING_DIMENSION={raw_dimension!r} is not positive: the runtime "
                "falls back to the model default while the importer refuses to embed"
            )
    runtime_dim = vector_index_dimension(env)
    if runtime_dim is not None:
        importer_dim = embeddings_module.settings_from_env(env).dimension
        if importer_dim != runtime_dim:
            errors.append(
                f"vector index dimension {runtime_dim} (runtime) does not match the "
                f"importer's {importer_dim}; an F32_BLOB({runtime_dim}) column would "
                "reject the written vectors"
            )
    return errors


def replica_gaps(env: dict[str, str]) -> list[str]:
    """Extra prerequisites a remote replica needs beyond the local ones."""
    if not env.get("LIBSQL_URL", "").strip():
        return []
    gaps = [
        "a remote replica requires the non-default cargo feature "
        "libsql-remote-replica (WI#331), which default builds do not compile in "
        "because the libsql 0.6.0 remote chain carries accepted RustSec advisories",
        "the backend exposes no sync primitive, so replica synchronization cannot "
        "be verified from the daemon; an out-of-band read of the remote is required",
    ]
    if not env.get("LIBSQL_AUTH_TOKEN", "").strip():
        gaps.append("LIBSQL_URL is set without LIBSQL_AUTH_TOKEN, which the runtime rejects")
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
