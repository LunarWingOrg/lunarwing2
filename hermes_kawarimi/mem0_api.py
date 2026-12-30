"""Read Mem0's API-backed stores (platform and self-hosted).

``mem0.json``'s ``mode: platform`` and a self-hosted deployment behind
``MEM0_HOST`` keep facts behind an HTTP API with no local copy, so the
on-disk readers in :mod:`hermes_kawarimi.memory_providers` cannot see them and
the import reports the memory as *not carried*. This module reads them over
HTTP instead, so an agent using Mem0's hosted memory imports its facts the same
way a local-Qdrant agent does.

**The endpoint is operator-supplied, never home-supplied.** The source home is
untrusted input and ``--apply`` runs as root, so a ``MEM0_HOST`` found in
``mem0.json`` or ``.env`` could point the importer (and the agent's API key) at
an internal service. Only ``--mem0-api-base`` decides where the request goes;
the home's own host setting is reported in the warning when it disagrees, and
plaintext HTTP is refused unless the host is loopback.

**The credential is the source agent's own.** ``MEM0_API_KEY`` is read from the
home (that is whose memories these are) and is only ever sent to the
operator-named base URL. It never appears in a warning, a log line or the
report.

Both response shapes Mem0 has shipped are accepted — a bare list, and
``{"results": [...]}`` / ``{"memories": [...]}`` — and pagination follows
``page``/``page_size`` until a short page or the fact cap.
"""

from __future__ import annotations

import json
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path

from hermes_kawarimi.memory_providers import (
    MAX_PROVIDER_FACTS,
    ProviderFact,
    ProviderStore,
)

PLATFORM_BASE_URL = "https://api.mem0.ai"
PLATFORM_PATH = "/v1/memories/"
SELF_HOSTED_PATH = "/memories"
REQUEST_TIMEOUT = 30.0
PAGE_SIZE = 100

# Loopback hosts may be reached over plaintext HTTP (a self-hosted Mem0 on the
# same machine); everything else must be HTTPS so the API key is not on the wire.
_LOOPBACK_HOSTS = frozenset({"localhost", "127.0.0.1", "::1", "[::1]"})


class Mem0ApiError(Exception):
    """Raised when the API cannot be read; the caller records it as a warning."""


@dataclass
class Mem0ApiConfig:
    """Where to read, and with whose credential."""

    base_url: str = PLATFORM_BASE_URL
    api_key: str = ""
    path: str = ""
    user_id: str = ""
    agent_id: str = ""

    @property
    def url(self) -> str:
        base = self.base_url.rstrip("/")
        path = self.path or (
            PLATFORM_PATH if base == PLATFORM_BASE_URL.rstrip("/") else SELF_HOSTED_PATH
        )
        if not path.startswith("/"):
            path = f"/{path}"
        return f"{base}{path}"


def config_from_home(home: Path, base_url: str) -> Mem0ApiConfig | None:
    """Build a config for *base_url*, or ``None`` when there is no credential.

    ``base_url`` must come from the operator (``--mem0-api-base``); this
    function never reads a host out of the home.
    """
    settings = _read_json(home / "mem0.json") or {}
    key = str(settings.get("api_key") or "").strip()
    if not key:
        key = _env_value(home / ".env", "MEM0_API_KEY")
    if not key:
        return None
    return Mem0ApiConfig(
        base_url=base_url.strip() or PLATFORM_BASE_URL,
        api_key=key,
        user_id=str(settings.get("user_id") or "").strip(),
        agent_id=str(settings.get("agent_id") or "").strip(),
    )


def validate(config: Mem0ApiConfig) -> str | None:
    """Return why this endpoint must not be dialled, or ``None`` when it may."""
    parsed = urllib.parse.urlparse(config.url)
    if parsed.scheme not in ("http", "https"):
        return f"mem0 API base {config.base_url!r} is not http(s)"
    if parsed.scheme == "http" and (parsed.hostname or "") not in _LOOPBACK_HOSTS:
        return (
            f"mem0 API base {config.base_url!r} is plaintext HTTP on a non-loopback "
            "host — refusing to send the API key in the clear"
        )
    if not parsed.hostname:
        return f"mem0 API base {config.base_url!r} has no host"
    return None


def read_mem0_api(config: Mem0ApiConfig) -> ProviderStore:
    """Read every fact the API returns for this principal."""
    store = ProviderStore(provider="mem0", source_path=config.url)
    if not config.api_key:
        store.warnings.append("no MEM0_API_KEY in the source home — memory not carried")
        return store
    refusal = validate(config)
    if refusal:
        store.warnings.append(refusal)
        return store

    facts: list[ProviderFact] = []
    page = 1
    while len(facts) < MAX_PROVIDER_FACTS:
        rows = _fetch_page(config, page)
        if not rows:
            break
        for row in rows:
            fact = _fact(row)
            if fact is not None:
                facts.append(fact)
        if len(rows) < PAGE_SIZE:
            break
        page += 1

    if len(facts) >= MAX_PROVIDER_FACTS:
        store.warnings.append(
            f"stopped at the {MAX_PROVIDER_FACTS}-fact cap; the store may hold more"
        )
    store.facts.extend(facts)
    return store


def _fetch_page(config: Mem0ApiConfig, page: int) -> list[dict]:
    query = {"page": str(page), "page_size": str(PAGE_SIZE)}
    if config.user_id:
        query["user_id"] = config.user_id
    if config.agent_id:
        query["agent_id"] = config.agent_id
    url = f"{config.url}?{urllib.parse.urlencode(query)}"

    request = urllib.request.Request(
        url,
        headers={
            "Accept": "application/json",
            # Platform uses `Token`; a self-hosted server accepts either, and
            # `Token` is the documented Mem0 spelling.
            "Authorization": f"Token {config.api_key}",
        },
        method="GET",
    )
    try:
        with urllib.request.urlopen(request, timeout=REQUEST_TIMEOUT) as response:
            raw = response.read()
    except (urllib.error.URLError, OSError, TimeoutError) as exc:
        # The exception text can carry the URL but never the Authorization
        # header, so the key cannot reach a log or the import report.
        raise Mem0ApiError(f"mem0 API request to {config.url} failed: {exc}") from exc

    try:
        data = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError) as exc:
        raise Mem0ApiError(f"mem0 API response from {config.url} is not JSON: {exc}") from exc
    return _rows(data)


def _rows(data: object) -> list[dict]:
    """Accept every response envelope Mem0 has shipped."""
    if isinstance(data, list):
        return [row for row in data if isinstance(row, dict)]
    if isinstance(data, dict):
        for key in ("results", "memories", "data"):
            rows = data.get(key)
            if isinstance(rows, list):
                return [row for row in rows if isinstance(row, dict)]
    return []


def _fact(row: dict) -> ProviderFact | None:
    """One API memory -> a provider fact, or ``None`` when it has no text."""
    content = row.get("memory")
    if not isinstance(content, str) or not content.strip():
        content = row.get("text") or row.get("data")
    if not isinstance(content, str) or not content.strip():
        return None

    promoted = {
        "id", "memory", "text", "data", "created_at", "updated_at", "categories", "tags",
    }
    attributes = {
        key: value
        for key, value in row.items()
        if key not in promoted and isinstance(value, (str, int, float, bool))
    }
    metadata = row.get("metadata")
    if isinstance(metadata, dict):
        attributes.update(
            {
                f"metadata.{key}": value
                for key, value in metadata.items()
                if isinstance(value, (str, int, float, bool))
            }
        )
    return ProviderFact(
        provider="mem0",
        source_id=str(row.get("id") or ""),
        content=content,
        category=_first_str(row.get("categories")),
        tags=_tags(row.get("categories")) or _tags(row.get("tags")),
        created_at=str(row.get("created_at") or ""),
        updated_at=str(row.get("updated_at") or ""),
        attributes=attributes,
    )


def _first_str(value: object) -> str:
    if isinstance(value, str):
        return value
    if isinstance(value, list):
        for item in value:
            if isinstance(item, str) and item.strip():
                return item
    return ""


def _tags(value: object) -> list[str]:
    if isinstance(value, str):
        return [part.strip() for part in value.split(",") if part.strip()]
    if isinstance(value, list):
        return [str(item).strip() for item in value if str(item).strip()]
    return []


def _read_json(path: Path) -> dict | None:
    if not path.is_file():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return data if isinstance(data, dict) else None


def _env_value(path: Path, key: str) -> str:
    """Read one key out of a ``KEY=VALUE`` env file, without importing it."""
    if not path.is_file():
        return ""
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeDecodeError):
        return ""
    for line in lines:
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        name, _, value = line.partition("=")
        if name.strip() != key:
            continue
        value = value.strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in ('"', "'"):
            value = value[1:-1]
        return value
    return ""
