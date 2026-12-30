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
redirects are refused and plaintext HTTP is refused unless the host is loopback.

**The credential is the source agent's own.** ``MEM0_API_KEY`` is read from the
home (that is whose memories these are) and is only ever sent to the
operator-named base URL. It never appears in a warning, a log line or the
report.

Platform paginates a filtered POST. The OSS REST server exposes a single
bounded top_k read, without a continuation cursor.
"""

from __future__ import annotations

import json
import urllib.parse
from dataclasses import dataclass, field
from pathlib import Path

from hermes_kawarimi.memory_providers import (
    MAX_PROVIDER_FACTS,
    ProviderFact,
    ProviderStore,
)
from hermes_kawarimi.provider_http import ProviderRequestError, request_json

PLATFORM_BASE_URL = "https://api.mem0.ai"
PLATFORM_PATH = "/v3/memories/"
SELF_HOSTED_PATH = "/memories"
PAGE_SIZE = 100
MAX_PAGES = 2_000
OSS_TOP_K = 1_000

# Loopback hosts may be reached over plaintext HTTP (a self-hosted Mem0 on the
# same machine); everything else must be HTTPS so the API key is not on the wire.
_LOOPBACK_HOSTS = frozenset({"localhost", "127.0.0.1", "::1", "[::1]"})


class Mem0ApiError(Exception):
    """Raised when the API cannot be read; the caller records it as a warning."""


@dataclass
class Mem0ApiConfig:
    """Where to read, and with whose credential."""

    base_url: str = PLATFORM_BASE_URL
    api_key: str = field(default="", repr=False)
    user_id: str = ""
    agent_id: str = ""
    run_id: str = ""

    @property
    def platform(self) -> bool:
        return self.base_url.rstrip("/").lower() == PLATFORM_BASE_URL

    @property
    def filters(self) -> dict[str, str]:
        return {
            name: value.strip()
            for name, value in (
                ("user_id", self.user_id), ("agent_id", self.agent_id), ("run_id", self.run_id)
            )
            if value.strip()
        }

    @property
    def url(self) -> str:
        base = self.base_url.rstrip("/")
        path = PLATFORM_PATH if self.platform else SELF_HOSTED_PATH
        return f"{base}{path}"


def api_configured(home: Path) -> bool:
    """Detect a reason to offer a read without using the home's host as a URL."""
    settings = _read_json(home / "mem0.json")
    return (
        settings is not None and settings.get("mode", "platform") != "oss"
    ) or bool(_env_value(home / ".env", "MEM0_HOST"))


def config_from_home(home: Path, base_url: str) -> Mem0ApiConfig | None:
    """Build a config for *base_url*, or ``None`` when there is no credential.

    ``base_url`` must come from the operator (``--mem0-api-base``); this
    function never reads a host out of the home.
    """
    settings = _read_json(home / "mem0.json") or {}

    def setting(name: str) -> str:
        value = settings.get(name)
        return value.strip() if isinstance(value, str) else ""

    key = setting("api_key")
    if not key:
        key = _env_value(home / ".env", "MEM0_API_KEY")
    if not key:
        return None
    return Mem0ApiConfig(
        base_url=base_url.strip(),
        api_key=key,
        user_id=setting("user_id"),
        agent_id=setting("agent_id"),
        run_id=setting("run_id"),
    )


def validate_base(base_url: str) -> str | None:
    """Return why this endpoint must not be dialled, or ``None`` when it may."""
    try:
        parsed = urllib.parse.urlsplit(base_url)
        _ = parsed.port
    except ValueError:
        return "invalid mem0 API base URL"
    if parsed.scheme not in ("http", "https"):
        return "mem0 API base is not http(s)"
    if not parsed.hostname or parsed.username is not None or parsed.query or parsed.fragment:
        return "mem0 API base needs a host and no credentials, query or fragment"
    if parsed.scheme == "http" and (parsed.hostname or "") not in _LOOPBACK_HOSTS:
        return "mem0 API base is plaintext HTTP on a non-loopback host"
    return None


def validate(config: Mem0ApiConfig) -> str | None:
    problem = validate_base(config.base_url)
    if problem:
        return problem
    if not config.filters:
        return "mem0 API read requires an explicit user_id, agent_id or run_id in mem0.json"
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

    if config.platform:
        _read_platform(config, store)
    else:
        limit = min(OSS_TOP_K, MAX_PROVIDER_FACTS)
        query = {**config.filters, "top_k": limit}
        data = _request(config, query, {"X-API-Key": config.api_key})
        rows = _rows(data)
        _add_rows(store, rows, set(), limit)
        # OSS has no page cursor. Older servers can ignore top_k and silently
        # return their default 20; a short response alone proves nothing.
        if (
            len(rows) >= limit
            or not isinstance(data, dict)
            or type(data.get("count")) is not int
            or data["count"] != store.count
            or data.get("next")
        ):
            store.warnings.append(
                f"self-hosted Mem0 returned {store.count} facts (top_k={limit}); "
                "no verified complete listing, import may be incomplete"
            )
    return store


def _read_platform(config: Mem0ApiConfig, store: ProviderStore) -> None:
    seen: set[str] = set()
    for page in range(1, MAX_PAGES + 1):
        data = _request(
            config, {"page": page, "page_size": PAGE_SIZE},
            {"Authorization": f"Token {config.api_key}"}, {"filters": config.filters},
        )
        if not isinstance(data, dict) or not isinstance(data.get("results"), list):
            raise Mem0ApiError("malformed Mem0 platform response")
        rows = data["results"]
        count = data.get("count")
        if type(count) is not int or count < 0 or "next" not in data:
            raise Mem0ApiError("malformed Mem0 platform pagination")
        previous = store.count
        _add_rows(store, rows, seen, min(PAGE_SIZE, MAX_PROVIDER_FACTS - previous))
        if data["next"] is None:
            if store.count != count:
                store.warnings.append(f"incomplete Mem0 listing: {store.count} of {count}")
            return
        # Never follow a server-provided URL with the source credential.
        if not isinstance(data["next"], str) or not data["next"]:
            raise Mem0ApiError("malformed Mem0 continuation")
        if store.count == previous:
            store.warnings.append("incomplete Mem0 listing: pagination made no progress")
            return
        if store.count >= MAX_PROVIDER_FACTS:
            store.warnings.append("incomplete Mem0 listing: fact cap reached")
            return
    store.warnings.append("incomplete Mem0 listing: request cap reached")


def _add_rows(store: ProviderStore, rows: list, seen: set[str], limit: int) -> None:
    before = store.count
    for row in rows[:limit]:
        if not isinstance(row, dict) or type(row.get("id")) not in (str, int):
            continue
        fact = _fact(row)
        if not fact or not fact.source_id.strip() or fact.source_id in seen:
            continue
        seen.add(fact.source_id)
        store.facts.append(fact)
    if store.count - before != len(rows):
        store.warnings.append("incomplete Mem0 listing: duplicate, malformed or excess rows")


def _request(config: Mem0ApiConfig, query: dict, headers: dict, body: dict | None = None) -> object:
    url = f"{config.url}?{urllib.parse.urlencode(query)}"
    try:
        return request_json(url, headers, body)
    except ProviderRequestError as exc:
        raise Mem0ApiError(f"mem0 API {exc}; import incomplete") from exc


def _rows(data: object) -> list:
    """Accept every response envelope Mem0 has shipped."""
    if isinstance(data, list):
        return data
    if isinstance(data, dict):
        for key in ("results", "memories", "data"):
            rows = data.get(key)
            if isinstance(rows, list):
                return rows
    raise Mem0ApiError("malformed mem0 API response; import incomplete")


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
        source_id=str(row["id"]),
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
