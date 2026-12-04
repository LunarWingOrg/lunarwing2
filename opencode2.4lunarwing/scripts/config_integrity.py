#!/usr/bin/env python3
"""Report the LLM endpoint the effective lane config resolves to, per request.

WI#1039: the runtime config the server reads is agent-writable, and an
upstream project document in the same workspace outranks it. The boot-time
placeholder guard (WI#330) can therefore be stale by the time traffic flows.
This module re-reads the effective config and the rendered ``OPENCODE2_BASE_URL``
(recorded on disk at boot) and compares the provider ``baseURL`` values against
it. The health server exposes the result at ``/config``; the runtime smoke suite
asserts it. Detection only — nothing here rewrites the config or the server.
"""

from __future__ import annotations

import json
import os
from pathlib import Path

EXPECTED_SUFFIX = "expected-base-url"
DEFAULT_CONFIG = "/workspace/.opencode/opencode2.json"
# Project documents upstream discovers by walking up from the session directory
# (packages/core/src/config/discovery.ts). They merge above OPENCODE_CONFIG.
PROJECT_DOCUMENTS = ("opencode.json", "opencode.jsonc", ".opencode/opencode.json",
                     ".opencode/opencode.jsonc")
WALK_DEPTH = 16


def expected_url(env: dict[str, str]) -> str | None:
    """The rendered endpoint recorded at boot, or ``None`` when not recorded."""
    path = Path(env.get("OPENCODE2_EXPECTED_BASE_URL_FILE")
                or f"{env.get('WORKSPACE_ROOT') or '/workspace'}/.opencode/{EXPECTED_SUFFIX}")
    try:
        value = path.read_text(encoding="utf-8").strip()
    except OSError:
        return None
    return value or None


def _documents(workspace: Path, limit: int = WALK_DEPTH) -> list[Path]:
    """Existing project documents from the workspace up, nearest last."""
    found: list[Path] = []
    for directory in [workspace, *workspace.parents][:limit]:
        for relative in PROJECT_DOCUMENTS:
            candidate = directory / relative
            try:
                if candidate.is_file():
                    found.append(candidate)
            except OSError:
                continue
    return found


def _providers(document: Path) -> dict[str, object] | None:
    try:
        parsed = json.loads(document.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return {}
    if not isinstance(parsed, dict):
        return {}
    providers = parsed.get("providers")
    return providers if isinstance(providers, dict) else {}


def _overlay_base_url(providers: dict[str, object], provider_id: str) -> str | None:
    entry = providers.get(provider_id)
    if not isinstance(entry, dict):
        return None
    settings = entry.get("settings")
    if not isinstance(settings, dict):
        return None
    base = settings.get("baseURL")
    return base if isinstance(base, str) else None


def resolve(env: dict[str, str]) -> dict[str, object]:
    """Resolve each provider's effective baseURL and compare it to the render.

    Later documents win (they are merged higher), matching upstream's walk-up
    discovery. ``expected`` is the rendered ``OPENCODE2_BASE_URL`` recorded at
    boot; with no record the comparison is skipped rather than guessed.
    """
    config = Path(env.get("OPENCODE_CONFIG") or DEFAULT_CONFIG)
    try:
        providers = _providers(config)
    except OSError as exc:
        return {"ok": False, "config": str(config), "error": str(exc)}
    if providers is None:
        return {"ok": False, "config": str(config), "error": "unreadable provider config"}
    overlaid = _documents(Path(env.get("WORKSPACE_ROOT") or "/workspace"))
    effective = {
        provider_id: _overlay_base_url(providers, provider_id)
        for provider_id in providers
    }
    for document in overlaid:
        for provider_id, entry in (_providers(document) or {}).items():
            url = _overlay_base_url({provider_id: entry}, provider_id)
            if url is not None:
                effective[provider_id] = url
    expected = expected_url(env)
    mismatched = sorted(
        provider for provider, url in effective.items()
        if expected is not None and url is not None and url.rstrip("/") != expected.rstrip("/")
    )
    missing = sorted(provider for provider, url in effective.items() if url is None)
    ok = not mismatched and expected is not None
    if mismatched:
        detail = f"baseURL drift: {mismatched}"
    elif expected is None:
        detail = "no rendered endpoint recorded"
    elif missing:
        detail = f"providers without a baseURL: {missing}"
    else:
        detail = "baseURL matches the rendered endpoint"
    if overlaid:
        detail += f"; project documents: {[str(doc) for doc in overlaid]}"
    return {
        "ok": ok,
        "config": str(config),
        "expected": expected,
        "effective": effective,
        "mismatched": mismatched,
        "overlaid": [str(doc) for doc in overlaid],
        "detail": detail,
    }
