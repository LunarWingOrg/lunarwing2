#!/usr/bin/env python3
"""Report the LLM endpoint the effective lane config resolves to, per request.

WI#1039: the runtime config the server reads is agent-writable, and an
upstream project document in the same workspace outranks it. The boot-time
placeholder guard (WI#330) can therefore be stale by the time traffic flows.
This module re-reads the effective config and the rendered ``OPENCODE2_BASE_URL``
(recorded on disk at boot) and compares the provider ``baseURL`` values against
it. The health server exposes the result at ``/config``; the runtime smoke suite
asserts it. Detection only — nothing here rewrites the config or the server.

Reads go through a tiny protocol so the same logic serves the local filesystem,
a live container (mt-admin's remote smoke) and test fixtures.
"""

from __future__ import annotations

import json
from pathlib import Path

EXPECTED_SUFFIX = "expected-base-url"
# The lane config's filename. The default path is derived from WORKSPACE_ROOT at
# resolve() time (see _config_path): the entrypoint renders the lane config to
# $WORKSPACE_ROOT/.opencode/opencode2.json, and WORKSPACE_ROOT is not always
# /workspace — the build-time entrypoint smoke
# (scripts/runtime_smoke_entrypoint.sh) points it at a scratch tree. A fixed
# /workspace default made the /config check report "missing or unreadable" on
# every build where WORKSPACE_ROOT differed (WI#1039 build break).
CONFIG_FILENAME = "opencode2.json"
DEFAULT_CONFIG = f"/workspace/.opencode/{CONFIG_FILENAME}"
DEFAULT_WORKSPACE_ROOT = "/workspace"
# Project documents upstream discovers by walking up from the session directory
# (packages/core/src/config/discovery.ts). They merge above OPENCODE_CONFIG.
PROJECT_DOCUMENTS = ("opencode.json", "opencode.jsonc", ".opencode/opencode.json",
                     ".opencode/opencode.jsonc")
WALK_DEPTH = 16


class Reader:
    """Minimal read interface: ``read_text`` returns None when absent."""

    def read_text(self, path: str) -> str | None:  # pragma: no cover - protocol
        raise NotImplementedError

    def is_file(self, path: str) -> bool:  # pragma: no cover - protocol
        raise NotImplementedError


class LocalReader(Reader):
    def __init__(self, root: str = "/") -> None:
        self.root = Path(root)

    def _path(self, path: str) -> Path:
        return self.root / path.lstrip("/") if self.root != Path("/") else Path(path)

    def read_text(self, path: str) -> str | None:
        try:
            return self._path(path).read_text(encoding="utf-8")
        except OSError:
            return None

    def is_file(self, path: str) -> bool:
        try:
            return self._path(path).is_file()
        except OSError:
            return False


def _ancestors(workspace: Path, limit: int = WALK_DEPTH) -> list[Path]:
    return [workspace, *workspace.parents][:limit]


def _documents(reader: Reader, workspace: str, limit: int = WALK_DEPTH) -> list[str]:
    """Existing project documents from the workspace up, nearest last."""
    found: list[str] = []
    for directory in _ancestors(Path(workspace), limit):
        for relative in PROJECT_DOCUMENTS:
            candidate = f"{directory}/{relative}"
            if reader.is_file(candidate):
                found.append(candidate)
    return found


def _providers(reader: Reader, document: str) -> dict[str, object] | None:
    raw = reader.read_text(document)
    if raw is None:
        return None
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        return {}
    if not isinstance(parsed, dict):
        return {}
    providers = parsed.get("providers")
    return providers if isinstance(providers, dict) else {}


def _overlay_base_url(entry: object) -> str | None:
    if not isinstance(entry, dict):
        return None
    settings = entry.get("settings")
    if not isinstance(settings, dict):
        return None
    base = settings.get("baseURL")
    return base if isinstance(base, str) else None


def workspace_root(env: dict[str, str]) -> str:
    """The workspace the lane config was rendered into.

    The entrypoint renders to ``$WORKSPACE_ROOT/.opencode/opencode2.json``, so
    every consumer of this module must derive the config path from the same
    variable. ``/workspace`` is only the fallback the entrypoint itself uses.
    """
    return env.get("WORKSPACE_ROOT") or DEFAULT_WORKSPACE_ROOT


def config_path(env: dict[str, str]) -> str:
    """The lane config the entrypoint rendered, honouring an operator override.

    ``OPENCODE_CONFIG`` wins when set (the entrypoint exports it, and an
    operator-set value is authoritative — WI#330). Otherwise derive from
    ``WORKSPACE_ROOT`` rather than assuming ``/workspace``: the build-time
    entrypoint smoke relocates the workspace to a scratch tree, and a fixed
    default made the /config check fail the whole image build (WI#1039).
    """
    override = env.get("OPENCODE_CONFIG")
    if override:
        return override
    return f"{workspace_root(env)}/.opencode/{CONFIG_FILENAME}"


def expected_url(reader: Reader, env: dict[str, str]) -> str | None:
    """The rendered endpoint recorded at boot, or ``None`` when not recorded."""
    path = env.get("OPENCODE2_EXPECTED_BASE_URL_FILE") or (
        f"{workspace_root(env)}/.opencode/{EXPECTED_SUFFIX}"
    )
    value = (reader.read_text(path) or "").strip()
    return value or None


def resolve(env: dict[str, str], reader: Reader | None = None) -> dict[str, object]:
    """Resolve each provider's effective baseURL and compare it to the render.

    Later documents win (they are merged higher), matching upstream's walk-up
    discovery. ``expected`` is the rendered ``OPENCODE2_BASE_URL`` recorded at
    boot; with no record the comparison is skipped rather than guessed.
    """
    reader = reader or LocalReader()
    config = config_path(env)
    providers = _providers(reader, config)
    if providers is None:
        return {"ok": False, "config": config,
                "error": f"{config} is missing or unreadable"}
    overlaid = _documents(reader, workspace_root(env))
    effective = {provider_id: _overlay_base_url(entry)
                 for provider_id, entry in providers.items()}
    for document in overlaid:
        for provider_id, entry in (_providers(reader, document) or {}).items():
            url = _overlay_base_url(entry)
            if url is not None:
                effective[provider_id] = url
    expected = expected_url(reader, env)
    mismatched = sorted(
        provider for provider, url in effective.items()
        if expected is not None and url is not None and url.rstrip("/") != expected.rstrip("/")
    )
    ok = not mismatched and expected is not None
    if mismatched:
        detail = f"baseURL drift: {mismatched}"
    elif expected is None:
        detail = "no rendered endpoint recorded"
    else:
        detail = "baseURL matches the rendered endpoint"
    if overlaid:
        detail += f"; project documents: {overlaid}"
    return {
        "ok": ok,
        "config": config,
        "expected": expected,
        "effective": effective,
        "mismatched": mismatched,
        "overlaid": overlaid,
        "detail": detail,
    }
