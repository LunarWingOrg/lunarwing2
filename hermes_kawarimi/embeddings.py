"""Regenerate ``memory_chunks`` projections (and embeddings) for imported docs.

Imported facts arrive without vectors: the source store embedded with a
different model (``qwen3-embedding-4b-q8`` at 2560 dims in the reference
home), so a carried vector would be meaningless to LunarWing's search. The
runtime can rebuild the projection itself — ``repair_stale_index_at_boot``
re-chunks documents whose ``indexed_at`` marker is NULL, and
``backfill_embeddings`` fills vectors. Full-text search works without vectors.

This module lets the importer do the work at populate time instead: it ports
``ic/src/workspace/chunker.rs::chunk_document`` verbatim and talks to the same
embedding endpoints the runtime uses (``openai`` / ``openai_compatible`` via
``POST {base}/v1/embeddings``, ``ollama`` via ``POST {base}/api/embed``).

Everything is fail-soft. A missing provider, an unreachable endpoint or a
dimension mismatch leaves the chunk's embedding NULL, which is exactly the
state the runtime's own backfill understands — the import never fails because
an embedding service was down. ``lunarwing_cloud`` is not supported here: it
needs the daemon's session manager, so those chunks are left for the runtime.
"""

from __future__ import annotations

import math
from dataclasses import dataclass, field

from hermes_kawarimi.provider_http import ProviderRequestError, request_json

# Mirrors ic/src/workspace/chunker.rs::ChunkConfig::default().
CHUNK_SIZE = 800
OVERLAP_PERCENT = 0.15
MIN_CHUNK_SIZE = 50

# The runtime rejects an input longer than this (embeddings.rs::max_input_length).
MAX_INPUT_LENGTH = 32_000

# Mirrors ic/src/config/embeddings.rs::default_dimension_for_model for the
# models this importer is likely to meet; anything else needs an explicit
# EMBEDDING_DIMENSION.
_KNOWN_DIMENSIONS = {
    "text-embedding-3-small": 1536,
    "text-embedding-3-large": 3072,
    "text-embedding-ada-002": 1536,
    "nomic-embed-text": 768,
    "mxbai-embed-large": 1024,
    "all-minilm": 384,
}
DEFAULT_DIMENSION = 1536


def default_dimension_for_model(model: str) -> int:
    """Mirror ``ic/src/config/embeddings.rs::default_dimension_for_model``.

    Public because the libSQL path resolves the runtime's vector-index
    dimension from the same table and must not drift from it.
    """
    return _KNOWN_DIMENSIONS.get(model, DEFAULT_DIMENSION)


# Paths the runtime refuses to index (ic/src/workspace/document.rs). Imported
# documents never use them, but a re-import of an agent that already had
# engine state must not give those paths a chunk projection either.
_ENGINE_RUNTIME_PATH = "engine/.runtime"


class EmbeddingError(Exception):
    """Raised when a provider cannot produce vectors; callers degrade to NULL."""


@dataclass
class EmbeddingSettings:
    """The tenant's embedding configuration, resolved from its env."""

    enabled: bool = False
    provider: str = "openai"
    model: str = "text-embedding-3-small"
    dimension: int = DEFAULT_DIMENSION
    base_url: str = "https://api.openai.com"
    api_key: str = field(default="", repr=False)
    unsupported: str = ""

    @property
    def usable(self) -> bool:
        return self.enabled and not self.unsupported


def settings_from_env(env: dict[str, str]) -> EmbeddingSettings:
    """Use only explicitly enabled tenant env settings; DB settings need runtime backfill."""
    settings = EmbeddingSettings(
        enabled=_bool(env.get("EMBEDDING_ENABLED"), False),
        provider=(env.get("EMBEDDING_PROVIDER") or "openai").strip().lower(),
        model=(env.get("EMBEDDING_MODEL") or "text-embedding-3-small").strip(),
    )
    settings.dimension = _int(
        env.get("EMBEDDING_DIMENSION"), _KNOWN_DIMENSIONS.get(settings.model, DEFAULT_DIMENSION)
    )
    if settings.provider == "ollama":
        settings.base_url = (env.get("OLLAMA_BASE_URL") or "http://localhost:11434").rstrip("/")
    elif settings.provider == "lunarwing_cloud":
        # Needs the daemon's session manager; the runtime backfills instead.
        settings.unsupported = (
            "EMBEDDING_PROVIDER=lunarwing_cloud needs the daemon session; "
            "chunks are left unembedded for the runtime backfill"
        )
    elif settings.provider in ("openai", "openai_compatible"):
        settings.api_key = (env.get("OPENAI_API_KEY") or "").strip()
        settings.base_url = (
            env.get("EMBEDDING_BASE_URL") or "https://api.openai.com"
        ).rstrip("/")
        if not settings.api_key:
            settings.unsupported = "no OPENAI_API_KEY in the tenant env"
    else:
        settings.unsupported = "unsupported EMBEDDING_PROVIDER; leaving vectors for backfill"

    if settings.enabled and settings.dimension < 1:
        settings.unsupported = f"EMBEDDING_DIMENSION={settings.dimension} is not positive"
    return settings


def chunk_document(content: str) -> list[str]:
    """Split *content* exactly as ``chunker.rs::chunk_document`` does."""
    if not content:
        return []
    words = content.split()
    if not words:
        return []
    if len(words) <= CHUNK_SIZE:
        return [content]

    overlap = int(CHUNK_SIZE * OVERLAP_PERCENT)
    step = max(CHUNK_SIZE - overlap, 1)
    chunks: list[str] = []
    start = 0
    while start < len(words):
        end = min(start + CHUNK_SIZE, len(words))
        chunk_words = words[start:end]
        if len(chunk_words) < MIN_CHUNK_SIZE and chunks:
            # Rust merges a tiny trailing chunk into the previous one and stops.
            chunks[-1] = f"{chunks[-1]} {' '.join(chunk_words)}"
            break
        chunks.append(" ".join(chunk_words))
        start += step
        if start + MIN_CHUNK_SIZE >= len(words) and end == len(words):
            break
    return chunks


def is_search_indexable_path(path: str) -> bool:
    """Mirror ``document.rs::is_search_indexable_path`` for imported paths."""
    if path == _ENGINE_RUNTIME_PATH or path.startswith(f"{_ENGINE_RUNTIME_PATH}/"):
        return False
    segments = path.split("/")
    if len(segments) >= 4 and segments[0] == "engine" and segments[1] == "projects":
        if segments[3] == "missions":
            return False
        if len(segments) == 4 and (
            segments[3] == "missions.json" or segments[3].startswith("missions.json.")
        ):
            return False
    return True


def embed_batch(settings: EmbeddingSettings, texts: list[str]) -> list[list[float]]:
    """Embed *texts* with the tenant's provider, or raise :class:`EmbeddingError`.

    Validation is **all-or-nothing per call**, not per vector: one short
    vector or one invalid component raises, so the caller gets no vectors at
    all and leaves every chunk of this document NULL for the runtime backfill.
    It does not return the good vectors of a partly bad response, and a
    document that fails this way does not affect the next one. Callers that
    need per-vector leniency must apply it themselves; stubbing this function
    bypasses :func:`_check_vectors` and will not reproduce that behaviour.
    """
    if not texts:
        return []
    if not settings.usable:
        raise EmbeddingError(settings.unsupported or "embeddings are not enabled")
    _reject_oversized(texts)

    payload = {"model": settings.model, "input": texts}
    key = settings.api_key if settings.provider in ("openai", "openai_compatible") else ""
    data = _post(_embed_url(settings), payload, key)
    return _check_vectors(_vectors_from(settings, data), texts, settings.dimension)


def _reject_oversized(texts: list[str]) -> None:
    for text in texts:
        if len(text) > MAX_INPUT_LENGTH:
            raise EmbeddingError(
                f"a chunk is {len(text)} chars (> {MAX_INPUT_LENGTH}); "
                "the provider rejects it"
            )


def _embed_url(settings: EmbeddingSettings) -> str:
    """The endpoint the runtime's provider would call for these settings."""
    if settings.provider == "ollama":
        return f"{settings.base_url}/api/embed"
    return f"{settings.base_url}/v1/embeddings"


def _vectors_from(settings: EmbeddingSettings, data: dict[str, object]) -> object:
    """Pull the vector list out of whichever envelope this provider returns."""
    if settings.provider == "ollama":
        return data.get("embeddings")
    items = data.get("data")
    if not isinstance(items, list):
        return None
    return [item.get("embedding") if isinstance(item, dict) else None for item in items]


def _check_vectors(
    vectors: object, texts: list[str], dimension: int
) -> list[list[float]]:
    """Validate a whole response, or raise — never return a partial result.

    A batch is refused as a unit: the count must match ``texts``, every vector
    must have exactly ``dimension`` components, and every component must be a
    finite in-range number. The first failure raises, so a response with one
    bad vector yields no vectors rather than the good ones.
    """
    if not isinstance(vectors, list) or len(vectors) != len(texts):
        raise EmbeddingError("provider returned no usable embedding list")
    for vector in vectors:
        if not isinstance(vector, list) or len(vector) != dimension:
            got = len(vector) if isinstance(vector, list) else "?"
            raise EmbeddingError(f"provider returned {got} dims, expected {dimension}")
        # pgvector stores finite float32 components. Reject booleans, strings
        # and out-of-range JSON numbers before conversion or a database write.
        for value in vector:
            if (
                type(value) not in (int, float)
                or abs(value) > 3.4028234663852886e38
                or not math.isfinite(value)
            ):
                raise EmbeddingError("provider returned an invalid embedding component")
    return [[float(value) for value in vector] for vector in vectors]


def _post(url: str, payload: dict[str, object], api_key: str) -> dict[str, object]:
    """POST JSON and parse the JSON response; never leak the key in an error."""
    headers = {"Authorization": f"Bearer {api_key}"} if api_key else {}
    try:
        data = request_json(url, headers, payload)
    except ProviderRequestError as exc:
        raise EmbeddingError(f"embedding {exc}") from exc
    if not isinstance(data, dict):
        raise EmbeddingError("embedding response is not an object")
    return data


def _bool(value: str | None, default: bool) -> bool:
    if value is None or not value.strip():
        return default
    return value.strip().lower() in ("1", "true", "yes", "on")


def _int(value: str | None, default: int) -> int:
    try:
        return int(str(value).strip())
    except (TypeError, ValueError):
        return default
