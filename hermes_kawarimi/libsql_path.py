"""The managed libSQL import path: what it needs, and what is still refused.

The importer populates PostgreSQL and **deliberately provisioned** libSQL-local
tenants. It refuses everything else, and this module is the single place that
classifies a tenant env and lists what is still missing.

Three independent prerequisites gated a managed libSQL import:

1. **Provisioning — closed.** ``mt-admin`` now takes
   ``add-tenant --database-backend {postgres,libsql-local}`` (WI#1318). The
   choice is recorded in the port registry, ``06-env-generation.sh`` renders
   ``DATABASE_BACKEND=libsql`` with a ``LIBSQL_PATH`` inside the tenant's own
   state directory and no PostgreSQL credentials, and every PostgreSQL
   lifecycle verb short-circuits for such a tenant. Because the daemon owns the
   database file there is no ``start-pg`` equivalent: the populate window is
   ``stop-writers`` + ``stop-tenant`` and nothing else.
2. **Vector-index-compatible writes — closed.** With embeddings enabled the
   runtime sets up ``idx_memory_chunks_embedding`` over
   ``libsql_vector_idx(embedding)`` with an ``F32_BLOB(N)`` column during
   ``run_migrations()``, and the index checks vector dimensions on insert.
   ``hermes_kawarimi.libsql_store`` writes through the ``libsql`` driver
   (declared and pinned for CI), which maintains that index, and binds exactly
   ``N * 4`` little-endian f32 bytes. A **configured** dimension mismatch —
   usable importer settings that disagree with the tenant's index — refuses
   the tenant before the first write; only an individual mis-sized vector
   returned by a provider is left NULL for the runtime backfill instead of
   aborting the import.
3. **Replica verification — open.** A remote replica needs the non-default
   ``libsql-remote-replica`` feature (WI#331) and writes delegated to the
   primary; mt-admin provisions no such tenant and the importer refuses one it
   finds. ``libsql_store.compare_replica`` compares every column of the
   content tables (and selected ``agent_jobs`` columns) in local files only.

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

# ic/src/config/database.rs::DatabaseBackend::from_str.
_RUNTIME_POSTGRES = ("postgres", "postgresql", "pg")
_RUNTIME_LIBSQL = ("libsql", "turso", "sqlite")

# What mt-admin writes into lunarwing.env to record a deliberate choice
# (ic/scripts/mt-admin-lib/06-env-generation.sh). Only a tenant carrying this
# marker may be populated as libSQL; a libSQL env without it was never
# provisioned for it and stays refused.
PROVISIONED_MARKER = "LUNARWING_MT_DATABASE_BACKEND"
PROVISIONED_LIBSQL = "libsql-local"

# Prerequisites a remote replica still needs. Local provisioning and the local
# writer have landed (mt-admin renders LIBSQL_PATH and the marker, and
# libsql_store writes through the index-maintaining driver), so what remains
# is specific to a replica: mt-admin provisions no replica at all, and a
# replica has no local file whose populate window the importer could own.
PROVISION_GAPS = (
    (
        "mt-admin provisions no replica: add-tenant --database-backend accepts only "
        "{postgres,libsql-local} and renders neither LIBSQL_URL nor LIBSQL_AUTH_TOKEN "
        "(ic/scripts/mt-admin-lib/06-env-generation.sh)"
    ),
    (
        "a replica has no local populate window: the daemon writes through the "
        "primary, so stop-writers / stop-tenant cannot quiesce the writer"
    ),
    (
        "mt-admin would have to deliver LIBSQL_AUTH_TOKEN to the tenant env as a "
        "secret, and refuse to start a tenant whose replica cannot be reached"
    ),
)

WRITE_GAPS = (
    (
        "the managed --apply path still writes the local file: loader._populate_libsql "
        "opens LIBSQL_PATH, which on a replica never reaches the primary"
    ),
    (
        "a replica import must delegate writes to the primary and use libsql_store's "
        "rowid tie repair, because libSQL has no conversation_messages.write_order column"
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
        # writes and must keep importing exactly as it does today. A
        # deliberately provisioned libSQL-local tenant is supported for the
        # same reason: an assessment here never decides the outcome, the
        # writer does, and it answers a mismatch before its first write
        # (``libsql_store._check_vector_index``).
        return self.backend in (POSTGRES, LIBSQL_LOCAL)

    @property
    def refusal(self) -> str | None:
        """A single operator-facing reason, or None when the env is supported.

        A supported env is still refused by the writer when embeddings are
        enabled and the tenant cannot hold the vectors this import would
        write. Two mismatches are different and must not be read as one:

        * a **configured** mismatch — the importer's usable settings disagree
          with the dimension the migration resolves, or embeddings are enabled
          for the importer but the migration skipped index setup — makes
          ``libsql_store._check_vector_index`` refuse the tenant *before*
          writing anything, so no partial import is left behind;
        * an individual **malformed or mis-sized vector** returned by a
          provider is dropped by ``libsql_store._vector_blob`` with a warning,
          leaving that one chunk NULL for the runtime backfill instead of
          aborting the transaction.
        """
        if self.supported:
            return None
        parts = [
            f"managed imports require DATABASE_BACKEND={POSTGRES} or a tenant "
            f"provisioned with {PROVISIONED_MARKER}={PROVISIONED_LIBSQL}; refusing to populate"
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


def provisioned_backend(env: dict[str, str]) -> str:
    """The backend mt-admin deliberately provisioned, or "" when it recorded none.

    Padding is tolerated here on purpose: no runtime code reads
    ``LUNARWING_MT_DATABASE_BACKEND``, so a padded marker cannot make the
    importer and the daemon disagree about which database is in use.
    """
    return env.get(PROVISIONED_MARKER, "").strip()


def classify(env: dict[str, str]) -> str:
    """Which backend the tenant env selects.

    Every value is read **raw**, exactly as the daemon reads it
    (``ic/src/config/helpers.rs::optional_env`` returns the environment string
    untrimmed, and ``DatabaseBackend::from_str`` only lowercases it). Case is
    therefore normalized and padding is **not**: a padded ``" libsql "`` is a
    spelling the runtime rejects at startup, so classifying it as importable
    would populate a tenant whose daemon cannot boot.

    ``LIBSQL_URL`` wins over the backend field: a replica is never guessed
    away, and any non-empty value counts — including whitespace, which the
    runtime still treats as a replica request (``libsql_url.is_some()``) and
    refuses without ``LIBSQL_AUTH_TOKEN``.

    A libSQL env is only ``LIBSQL_LOCAL`` when mt-admin recorded the deliberate
    choice. The marker is what decides, not the spelling: the runtime's own
    libSQL aliases (``turso``, ``sqlite``) are accepted on a marked env,
    because the daemon reads the same alias set and the writer's dialect
    handling does not depend on the name. A libSQL env **without** the marker
    — hand-written, or a tenant from before WI#1318 — is ``UNKNOWN`` and stays
    refused whatever its spelling, because populating a backend nobody
    provisioned is exactly the silent-wrong-target hazard this module exists to
    prevent. The PostgreSQL side stays strict in the other direction: only the
    canonical ``postgres`` is populated, since its aliases were never exercised
    against the importer. An absent or empty ``DATABASE_BACKEND`` is the
    runtime's own default (PostgreSQL), not an unknown backend.
    """
    if env.get("LIBSQL_URL", ""):
        return LIBSQL_REMOTE
    backend = (env.get("DATABASE_BACKEND") or "").lower()
    if not backend:
        # optional_env skips an empty value, so the daemon falls back to
        # DatabaseBackend::default() — PostgreSQL.
        return POSTGRES
    if backend == POSTGRES:
        return POSTGRES
    if backend in _RUNTIME_LIBSQL:
        if provisioned_backend(env) == PROVISIONED_LIBSQL:
            return LIBSQL_LOCAL
        return UNKNOWN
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
    """Extra prerequisites a remote replica needs beyond the local ones.

    Both values are read raw, like the daemon's: ``LIBSQL_URL`` counts as set
    for any non-empty string (whitespace included — ``optional_env`` only skips
    an *empty* value, and ``libsql_url.is_some()`` then demands a token), and
    ``LIBSQL_AUTH_TOKEN`` must be a non-empty string to satisfy that demand.
    """
    if not env.get("LIBSQL_URL", ""):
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
    if not env.get("LIBSQL_AUTH_TOKEN", ""):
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
    if backend == LIBSQL_LOCAL:
        # mt-admin provisioned it and libsql_store writes it through the driver
        # that maintains the vector index, so a local tenant has no open
        # prerequisite. Parity is still reported, and the writer decides what
        # it means: a configured mismatch with usable embeddings refuses the
        # tenant before its first write, while a single mis-sized vector from
        # a provider is left NULL for the runtime backfill.
        return Assessment(
            backend=backend,
            vector_dimension=vector_index_dimension(env),
            gaps=[],
            parity_errors=parity_errors(env),
        )
    # A remote replica keeps the provisioning and write prerequisites open
    # (they are only closed for a local file); an unrecognised backend is
    # refused on its own, without inventing prerequisites for it.
    gaps = [*PROVISION_GAPS, *WRITE_GAPS] if backend == LIBSQL_REMOTE else []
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
