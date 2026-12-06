#!/usr/bin/env python3
"""Report the LLM endpoint the effective lane config resolves to, per request.

WI#1039: the runtime config the server reads is agent-writable, and an
upstream project document in the same workspace outranks it. The boot-time
placeholder guard (WI#330) can therefore be stale by the time traffic flows.
This module re-reads the effective config and the rendered ``OPENCODE2_BASE_URL``
(recorded on disk at boot) and compares the provider ``baseURL`` values against
it. The health server exposes the result at ``/config``; the runtime smoke suite
asserts it. Detection only — nothing here rewrites the config or the server.

WI#1046 made the comparison fail closed. Upstream resolves a provider endpoint
from ``settings.baseURL`` or the v1 ``options.baseURL`` an agent can also write
(and the migrated spelling is ``settings.baseURL``), and it discovers project
documents by walking up from the *session* directory. A provider whose endpoint
cannot be resolved is a mismatch, an empty provider set is a failure, a model
selection naming a provider that does not exist is a failure, an unparseable
lane config is a failure, and documents in a workspace session subdirectory are
discovered too.

Reads go through a tiny protocol so the same logic serves the local filesystem,
a live container (mt-admin's remote smoke) and test fixtures.

WI#1071: the same fail-closed rule holds for a discovered project document. A
document that exists but cannot be read — a 0600 file owned by the other split
uid, a planted FIFO, one bad byte — carries provider overrides that never reach
``effective``, so it is a failure with its own detail and ``error``, not a
passing suffix. ``exists`` is the separate protocol answer that tells
"present but unreadable" apart from "absent".
"""

from __future__ import annotations

import json
import stat
from pathlib import Path

EXPECTED_SUFFIX = "expected-base-url"
CONFIG_NAME = "opencode2.json"
DEFAULT_WORKSPACE = "/workspace"
# Project documents upstream discovers by walking up from the session directory
# (packages/core/src/config/discovery.ts). They merge above OPENCODE_CONFIG.
PROJECT_DOCUMENTS = ("opencode.json", "opencode.jsonc", ".opencode/opencode.json",
                     ".opencode/opencode.jsonc")
# The two provider keys that carry the endpoint. ``options.baseURL`` is the v1
# spelling an agent can still write; upstream's migrateStandardProvider spreads
# it *over* ``settings`` (``{...options.settings, baseURL: options.settings.baseURL
# || info.api}``), so a v1 spelling that disagrees wins over the v2 one
# (packages/core/src/v1/config/migrate.ts, provider-options.ts).
BASE_URL_KEYS = ("options", "settings")
WALK_DEPTH = 16


class Reader:
    """Minimal read interface: ``read_text`` returns None when absent.

    ``read_text`` raises :class:`Unreadable` when something occupies the path
    but its bytes cannot be used — a non-regular file (FIFO, socket, device),
    a decode failure, or a filesystem error other than absence.

    ``list_dir`` is optional: implementations that cannot list a directory
    return ``None`` and the walker falls back to path ancestors alone.

    ``exists`` answers "is anything at this path" for a caller that has no
    ``stat``. It defaults to ``False`` so implementations predating it still
    work; a path that exists but is not regular is then reported as unreadable
    only where that answer is available (WI#1071).
    """

    def read_text(self, path: str) -> str | None:  # pragma: no cover - protocol
        raise NotImplementedError

    def is_file(self, path: str) -> bool:  # pragma: no cover - protocol
        raise NotImplementedError

    def exists(self, path: str) -> bool:
        return False  # pragma: no cover - protocol

    def list_dir(self, path: str) -> list[str] | None:
        return None  # pragma: no cover - protocol


class Unreadable(Exception):
    """The path holds something that is not a readable regular file.

    WI#1047: both the lane config and the boot record live in the agent's own
    workspace mount, so the agent decides what sits at those paths. A FIFO
    blocks ``open()`` with no timeout, a directory raises ``IsADirectoryError``
    only after the open is attempted, and one bad byte raises
    ``UnicodeDecodeError``. All three are the same answer to the caller: the
    file exists but cannot be scored, which is a hard failure, not "absent".
    """


def _read_regular(path: Path) -> str | None:
    """Read ``path`` only when it is a regular file (symlinks followed)."""
    try:
        info = path.stat()
    except (FileNotFoundError, NotADirectoryError):
        return None
    except OSError as exc:
        raise Unreadable(f"{path}: {exc.strerror or exc}") from exc
    if not stat.S_ISREG(info.st_mode):
        raise Unreadable(f"{path} is not a regular file")
    try:
        return path.read_text(encoding="utf-8")
    except UnicodeDecodeError as exc:
        raise Unreadable(f"{path} is not valid UTF-8: {exc.reason}") from exc
    except OSError as exc:
        raise Unreadable(f"{path}: {exc.strerror or exc}") from exc


class LocalReader(Reader):
    def __init__(self, root: str = "/") -> None:
        self.root = Path(root)

    def _path(self, path: str) -> Path:
        return self.root / path.lstrip("/") if self.root != Path("/") else Path(path)

    def read_text(self, path: str) -> str | None:
        return _read_regular(self._path(path))

    def is_file(self, path: str) -> bool:
        try:
            return stat.S_ISREG(self._path(path).stat().st_mode)
        except OSError:
            return False

    def exists(self, path: str) -> bool:
        # ``stat`` (not ``executable``/``readable``) so a 0600 document owned by
        # the other uid is still "present" to a reader that cannot open it.
        try:
            self._path(path).stat()
        except OSError:
            return False
        return True

    def list_dir(self, path: str) -> list[str] | None:
        try:
            return sorted(entry.name for entry in self._path(path).iterdir())
        except OSError:
            return None


def _ancestors(workspace: Path, limit: int = WALK_DEPTH) -> list[Path]:
    return [workspace, *workspace.parents][:limit]


def _search_dirs(reader: Reader, env: dict[str, str]) -> list[Path]:
    """Every directory a project document may live in, outermost first.

    Upstream starts at the session directory (``location.directory``) and walks
    up. Sessions created by this lane root at the workspace, so the workspace
    chain is the default; ``OPENCODE_SESSION_DIR`` carries a deeper session
    workdir when one is known. Workspace children are included as well so a
    document planted in an untracked task directory is still seen.
    """
    workspace = Path(env.get("WORKSPACE_ROOT") or DEFAULT_WORKSPACE)
    session = Path(env.get("OPENCODE_SESSION_DIR") or workspace)
    directories = set(_ancestors(session)) | set(_ancestors(workspace))
    directories.update(workspace / child for child in reader.list_dir(str(workspace)) or [])
    return sorted(directories, key=lambda directory: (len(directory.parts), str(directory)))


def _documents(reader: Reader, env: dict[str, str]) -> tuple[list[str], list[str]]:
    """Project documents, outermost first so the nearest one wins.

    Returns ``(regular, not_regular)``. ``not_regular`` holds paths that exist
    but are not regular files (a planted FIFO/socket/device, or a directory
    where a document belongs): they are reported without being opened, because
    opening a FIFO blocks with no timeout (WI#1047). A reader that cannot
    answer ``exists`` (WI#1071) only ever produces ``regular`` entries.
    """
    found: list[str] = []
    not_regular: list[str] = []
    for directory in _search_dirs(reader, env):
        for relative in PROJECT_DOCUMENTS:
            candidate = f"{directory}/{relative}"
            if reader.is_file(candidate):
                found.append(candidate)
            elif reader.exists(candidate):
                not_regular.append(candidate)
    return found, not_regular


def _load(reader: Reader, document: str) -> tuple[dict[str, object] | None, str | None]:
    """Parse a config document, or say why it could not be parsed.

    ``None``/``None`` means absent or unreadable. An unparseable document is an
    error rather than an empty provider set: folding it into ``{}`` scored a
    truncated write as a match (WI#1046 addendum).
    """
    raw = reader.read_text(document)
    if raw is None:
        return None, None
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as exc:
        return None, f"not valid JSON ({exc.lineno}:{exc.colno})"
    if not isinstance(parsed, dict):
        return None, "not a JSON object"
    providers = parsed.get("providers", {})
    if not isinstance(providers, dict):
        return None, "providers is not an object"
    return parsed, None


def _providers(parsed: dict[str, object] | None) -> dict[str, object]:
    if parsed is None:
        return {}
    providers = parsed.get("providers")
    return providers if isinstance(providers, dict) else {}


def _entry_urls(entry: object) -> list[str]:
    """Every ``baseURL`` spelling a provider entry supplies (v2 first, then v1)."""
    if not isinstance(entry, dict):
        return []
    urls: list[str] = []
    for key in BASE_URL_KEYS:
        block = entry.get(key)
        if isinstance(block, dict):
            url = block.get("baseURL")
            if isinstance(url, str):
                urls.append(url)
    return urls


def _model_provider(selection: object) -> str | None:
    """The provider id a ``model`` selection names, in either upstream shape."""
    if isinstance(selection, dict):
        provider = selection.get("providerID")
        return provider if isinstance(provider, str) and provider else None
    if isinstance(selection, str):
        provider, _, _ = selection.partition("/")
        return provider or None
    return None


def expected_record_path(env: dict[str, str]) -> str:
    """The boot record of ``OPENCODE2_BASE_URL`` the entrypoint writes."""
    return env.get("OPENCODE2_EXPECTED_BASE_URL_FILE") or (
        f"{env.get('WORKSPACE_ROOT') or '/workspace'}/.opencode/{EXPECTED_SUFFIX}"
    )


def expected_url(reader: Reader, env: dict[str, str]) -> str | None:
    """The rendered endpoint recorded at boot, or ``None`` when not recorded."""
    value = (reader.read_text(expected_record_path(env)) or "").strip()
    return value or None


def config_path(env: dict[str, str]) -> str:
    """The lane config the server reads, resolved the way the entrypoint sets it.

    ``OPENCODE_CONFIG`` wins (the entrypoint exports the materialized path).
    Otherwise it is ``$WORKSPACE_ROOT/.opencode/opencode2.json``, matching the
    entrypoint's own default. Resolving that fallback against a hardcoded
    ``/workspace`` breaks the build-time started-entrypoint smoke, which roots
    the workspace under /tmp and therefore carries no ``OPENCODE_CONFIG`` in
    the process env: the entrypoint writes the config where the server reads
    it, but a fixed default looked in the image path and reported it missing.
    """
    explicit = env.get("OPENCODE_CONFIG")
    if explicit:
        return explicit
    workspace = (env.get("WORKSPACE_ROOT") or DEFAULT_WORKSPACE).rstrip("/") or "/"
    return f"{workspace}/.opencode/{CONFIG_NAME}"


def _compare(effective: dict[str, str | None], expected: str | None) -> tuple[list[str], list[str]]:
    """Providers whose endpoint differs from, or could not be compared to, the render."""
    mismatched: list[str] = []
    unresolved: list[str] = []
    for provider, url in effective.items():
        if url is None:
            unresolved.append(provider)
        elif expected is not None and url.rstrip("/") != expected.rstrip("/"):
            mismatched.append(provider)
    return sorted(mismatched), sorted(unresolved)


def _detail(mismatched: list[str], unresolved: list[str], unknown_model: str | None,
            expected: str | None, effective: dict[str, str | None]) -> str:
    parts: list[str] = []
    if not effective:
        parts.append("no providers in the effective config")
    if mismatched:
        parts.append(f"baseURL drift: {mismatched}")
    if unresolved:
        parts.append(f"baseURL unresolvable for: {unresolved}")
    if unknown_model is not None:
        parts.append(f"model selects unknown provider: {unknown_model}")
    if expected is None:
        parts.append("no rendered endpoint recorded")
    return "; ".join(parts) or "baseURL matches the rendered endpoint"


def _document_error(document: str, error: str) -> str:
    """One report entry, without repeating a path the reader message has."""
    return error if document in error else f"{document}: {error}"


def _document_detail(unreadable_documents: list[str]) -> str:
    """Detail rung for a project document that exists but cannot be scored."""
    return f"project document unreadable: {unreadable_documents}"


def resolve(env: dict[str, str], reader: Reader | None = None) -> dict[str, object]:
    """Resolve each provider's effective baseURL and compare it to the render.

    Later documents win (they are merged higher), matching upstream's walk-up
    discovery. ``expected`` is the rendered ``OPENCODE2_BASE_URL`` recorded at
    boot. Every provider resolves from ``settings.baseURL`` or the v1
    ``options.baseURL``; a provider that supplies neither counts as unresolved,
    so "cannot see the URL" is no longer scored as a match. An absent or empty
    provider set, an unparseable config, and a selected model whose provider
    does not exist all fail as well.

    An unreadable file (planted FIFO/dir, bad bytes — WI#1047) is also a hard
    failure carried in ``error``, never a pass: ``None`` means "absent", and
    scoring an unreadable file as absent would turn a corrupt config green.

    WI#1071: that applies to the discovered project documents too, not only
    the config and the record. A document the walk finds but cannot read may
    carry a repointing provider that simply never reaches ``effective``, so it
    fails like an unreadable config; an absent document still does not fail.
    """
    reader = reader or LocalReader()
    config = config_path(env)
    try:
        parsed, error = _load(reader, config)
    except Unreadable as exc:
        parsed, error = None, str(exc)
    if parsed is None:
        if error is not None:
            detail = f"config {config} is unreadable: {error.removeprefix(config).lstrip(': ')}"
        else:
            detail = f"config {config} is missing"
        return {"ok": False, "config": config, "error": detail, "detail": detail}
    discovered, not_regular = _documents(reader, env)
    overlaid: list[str] = []  # the documents actually applied
    effective: dict[str, str | None] = {}
    model = _model_provider(parsed.get("model"))
    unreadable_documents: list[str] = [
        _document_error(document, "not a regular file") for document in not_regular
    ]

    def apply(entries: dict[str, object]) -> None:
        for provider_id, entry in entries.items():
            urls = _entry_urls(entry)
            if urls:
                effective[provider_id] = urls[0]
            else:
                # Upstream deep-merges a document over its parent, so an entry
                # that names no endpoint leaves the inherited one standing; a
                # provider first declared without one stays unresolved.
                effective.setdefault(provider_id, None)

    apply(_providers(parsed))
    for document in discovered:
        try:
            overlaid_parsed, document_error = _load(reader, document)
        except Unreadable as exc:
            overlaid_parsed, document_error = None, str(exc)
        if overlaid_parsed is None:
            if document_error is not None:
                unreadable_documents.append(_document_error(document, document_error))
            continue
        overlaid.append(document)
        apply(_providers(overlaid_parsed))
        selected = _model_provider(overlaid_parsed.get("model"))
        if selected is not None:
            model = selected

    expected = None
    record_error = None
    record_path = expected_record_path(env)
    try:
        expected = expected_url(reader, env)
    except Unreadable as exc:
        record_error = str(exc)
    mismatched, unresolved = _compare(effective, expected)
    unknown_model = model if model is not None and model not in effective else None
    ok = (
        expected is not None
        and bool(effective)
        and not mismatched
        and not unresolved
        and unknown_model is None
        and record_error is None
        and not unreadable_documents
    )
    if record_error is not None:
        detail = f"rendered endpoint record {record_path} is unreadable: {record_error}"
        if mismatched or unresolved or unknown_model is not None:
            detail += f"; {_detail(mismatched, unresolved, unknown_model, expected, effective)}"
        if unreadable_documents:
            detail += f"; {_document_detail(unreadable_documents)}"
    elif unreadable_documents:
        # WI#1071: name the document and say "unreadable" on the failing line
        # itself rather than as a suffix on a passing one.
        detail = _document_detail(unreadable_documents)
        if mismatched or unresolved or unknown_model is not None:
            detail += f"; {_detail(mismatched, unresolved, unknown_model, expected, effective)}"
    else:
        detail = _detail(mismatched, unresolved, unknown_model, expected, effective)
    if overlaid:
        detail += f"; project documents: {overlaid}"
    report: dict[str, object] = {
        "ok": ok,
        "config": config,
        "expected": expected,
        "effective": effective,
        "mismatched": mismatched,
        "unresolved": unresolved,
        "model": model,
        "overlaid": overlaid,
        "detail": detail,
    }
    if record_error is not None:
        report["error"] = detail
    elif unreadable_documents:
        report["error"] = _document_detail(unreadable_documents)
    return report
