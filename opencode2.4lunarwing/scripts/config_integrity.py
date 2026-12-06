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

WI#1072: an explicit ``"baseURL": null`` in an entry *clears* the endpoint
instead of inheriting the parent document's. Upstream's ``mergeOverlay``
writes the ``null`` over the inherited value (``mergeRecord``,
``packages/core/src/aisdk-native.ts:41-44`` in the pinned v2.4.4 source), and
``Endpoint.merge``'s ``patch.baseURL ?? base.baseURL`` then falls back only
over a missing route default (``packages/ai/src/route/endpoint.ts:44``), so
the provider is left with no endpoint at all. A present null is therefore
scored ``unresolved`` and reported as cleared, never as inherited.

WI#1080: upstream does not parse config documents as strict JSON. Every source,
the ``opencode.json`` name included, goes through ``jsonc-parser``'s
``parse(text, errors, {allowTrailingComma: true})``
(``packages/core/src/config.ts:163``), so comments and trailing commas are
legal in all of them. A strict ``json.loads`` therefore scored a repointing
``opencode.jsonc`` as absent and answered green. Documents are uncommented and
trailing-comma-tolerant here before ``json.loads`` remains the final
validator, and a document that still fails to parse is now a hard failure
folded into ``ok`` rather than a detail-only note (the WI#1071 half): an
unreadable or corrupt overlay must not leave the base config's answer
standing.

Reads go through a tiny protocol so the same logic serves the local filesystem,
a live container (mt-admin's remote smoke) and test fixtures.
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
    """

    def read_text(self, path: str) -> str | None:  # pragma: no cover - protocol
        raise NotImplementedError

    def is_file(self, path: str) -> bool:  # pragma: no cover - protocol
        raise NotImplementedError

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


def _documents(reader: Reader, env: dict[str, str]) -> list[str]:
    """Existing project documents, outermost first so the nearest one wins."""
    found: list[str] = []
    for directory in _search_dirs(reader, env):
        for relative in PROJECT_DOCUMENTS:
            candidate = f"{directory}/{relative}"
            if reader.is_file(candidate):
                found.append(candidate)
    return found


def strip_jsonc(raw: str) -> str:
    """Remove JSONC comments and trailing commas outside strings.

    Mirrors the only parsing difference that matters for the detector:
    upstream runs every document through ``jsonc-parser`` with
    ``allowTrailingComma: true`` (``packages/core/src/config.ts:163`` at the
    pinned v2.4.4 ref), so ``//`` and ``/* */`` comments and one trailing
    comma before ``}``/``]`` are legal even in ``opencode.json``. Nothing else
    is relaxed: ``json.loads`` stays the final validator, so a genuine syntax
    error still errors.
    """
    out: list[str] = []
    index = 0
    size = len(raw)
    in_string = False
    while index < size:
        char = raw[index]
        if in_string:
            out.append(char)
            if char == "\\" and index + 1 < size:
                index += 1
                out.append(raw[index])
            elif char == '"':
                in_string = False
            index += 1
            continue
        if char == '"':
            in_string = True
            out.append(char)
            index += 1
            continue
        if raw.startswith("//", index):
            newline = raw.find("\n", index)
            index = size if newline < 0 else newline
            continue
        if raw.startswith("/*", index):
            close = raw.find("*/", index + 2)
            # An unterminated block comment swallows the rest; json.loads then
            # reports the truncation at the point the comment started.
            index = size if close < 0 else close + 2
            out.append(" ")
            continue
        if char in "}]":
            while out and out[-1].isspace():
                out.pop()
            if out and out[-1] == ",":
                out.pop()
            out.append(char)
            index += 1
            continue
        out.append(char)
        index += 1
    return "".join(out)


def _load(reader: Reader, document: str) -> tuple[dict[str, object] | None, str | None]:
    """Parse a config document, or say why it could not be parsed.

    ``None``/``None`` means absent or unreadable. An unparseable document is an
    error rather than an empty provider set: folding it into ``{}`` scored a
    truncated write as a match (WI#1046 addendum), and WI#1080 makes the caller
    fail ``ok`` on it instead of only noting it.
    """
    raw = reader.read_text(document)
    if raw is None:
        return None, None
    try:
        parsed = json.loads(strip_jsonc(raw))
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


# A ``baseURL`` value an entry can carry: the string it names, or ``null`` when
# the key is present and explicitly cleared.
Endpoint = str | None


def _entry_urls(entry: object) -> list[Endpoint]:
    """Every ``baseURL`` a provider entry supplies (v2 first, then v1).

    A key that is present with ``null`` contributes ``None``: upstream's
    ``mergeOverlay`` writes the null over the inherited value rather than
    keeping it (``mergeRecord``, ``packages/core/src/aisdk-native.ts:41-44``),
    so a later ``None`` clears an inherited endpoint (WI#1072). A key that is
    absent, or whose block is not an object, contributes nothing and inherits.
    """
    if not isinstance(entry, dict):
        return []
    urls: list[Endpoint] = []
    for key in BASE_URL_KEYS:
        block = entry.get(key)
        if isinstance(block, dict) and "baseURL" in block:
            url = block["baseURL"]
            if isinstance(url, str):
                urls.append(url)
            elif url is None:
                urls.append(None)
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
            expected: str | None, effective: dict[str, str | None],
            cleared: list[str] | None = None) -> str:
    parts: list[str] = []
    if not effective:
        parts.append("no providers in the effective config")
    if mismatched:
        parts.append(f"baseURL drift: {mismatched}")
    if unresolved:
        parts.append(f"baseURL unresolvable for: {unresolved}")
    if cleared:
        parts.append(f"baseURL cleared by an explicit null: {cleared}")
    if unknown_model is not None:
        parts.append(f"model selects unknown provider: {unknown_model}")
    if expected is None:
        parts.append("no rendered endpoint recorded")
    return "; ".join(parts) or "baseURL matches the rendered endpoint"


class _Effective:
    """The folded provider endpoints and which of them an explicit null cleared.

    Later documents apply over earlier ones, matching upstream's merge order.
    A string endpoint replaces the inherited one; a present ``None`` records a
    clear; an entry that names no endpoint inherits (``setdefault``).
    """

    def __init__(self) -> None:
        self.urls: dict[str, str | None] = {}
        self.cleared: set[str] = set()

    def apply(self, entries: dict[str, object]) -> None:
        for provider_id, entry in entries.items():
            found = _entry_urls(entry)
            if not found:
                self.urls.setdefault(provider_id, None)
                continue
            self.urls[provider_id] = found[0]
            if found[0] is None:
                self.cleared.add(provider_id)
            else:
                self.cleared.discard(provider_id)

    def still_cleared(self) -> list[str]:
        return sorted(provider for provider in self.cleared if self.urls.get(provider) is None)


def _fold(reader: Reader, parsed: dict[str, object], overlaid: list[str]) -> tuple[_Effective, object, list[str]]:
    """Apply the lane config then every document; return endpoints, model, bad documents.

    A malformed overlay document supplies nothing and is reported rather than
    failing the whole answer; a ``model`` selection from a later document wins.
    """
    state = _Effective()
    state.apply(_providers(parsed))
    model = _model_provider(parsed.get("model"))
    unreadable: list[str] = []
    for document in overlaid:
        try:
            document_parsed, document_error = _load(reader, document)
        except Unreadable as exc:
            document_parsed, document_error = None, str(exc)
        if document_parsed is None:
            if document_error is not None:
                unreadable.append(f"{document}: {document_error}")
            continue
        state.apply(_providers(document_parsed))
        selected = _model_provider(document_parsed.get("model"))
        if selected is not None:
            model = selected
    return state, model, unreadable


def resolve(env: dict[str, str], reader: Reader | None = None) -> dict[str, object]:
    """Resolve each provider's effective baseURL and compare it to the render.

    Later documents win (they are merged higher), matching upstream's walk-up
    discovery. ``expected`` is the rendered ``OPENCODE2_BASE_URL`` recorded at
    boot. Every provider resolves from ``settings.baseURL`` or the v1
    ``options.baseURL``; a provider that supplies neither counts as unresolved,
    so "cannot see the URL" is no longer scored as a match. An absent or empty
    provider set, an unparseable config, and a selected model whose provider
    does not exist all fail as well.

    An explicit ``"baseURL": null`` also fails: it is a present key, and
    upstream's merge writes it over the inherited value instead of keeping the
    parent's (WI#1072). An entry that omits the key still inherits.

    An unreadable file (planted FIFO/dir, bad bytes — WI#1047) is also a hard
    failure carried in ``error``, never a pass: ``None`` means "absent", and
    scoring an unreadable file as absent would turn a corrupt config green.

    Documents are parsed the way upstream parses them, through a JSONC pass
    that drops comments and trailing commas before ``json.loads`` (WI#1080),
    and a document that is still unreadable or unparseable is a failure
    folded into ``ok``: ``unreadable_documents`` no longer only decorates
    ``detail``, so a corrupt overlay cannot leave the base answer green
    (WI#1071).
    """
    reader = reader or LocalReader()
    config = config_path(env)
    try:
        parsed, error = _load(reader, config)
    except Unreadable as exc:
        parsed, error = None, str(exc)
    if parsed is None:
        if error is not None:
            detail = f"config {config} is unreadable: {error}"
        else:
            detail = f"config {config} is missing"
        return {"ok": False, "config": config, "error": detail, "detail": detail}
    overlaid = _documents(reader, env)
    state, model, unreadable_documents = _fold(reader, parsed, overlaid)
    effective = state.urls
    cleared = state.still_cleared()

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
            detail += f"; {_detail(mismatched, unresolved, unknown_model, expected, effective, cleared)}"
    else:
        detail = _detail(mismatched, unresolved, unknown_model, expected, effective, cleared)
    if overlaid:
        detail += f"; project documents: {overlaid}"
    if unreadable_documents:
        detail += f"; unreadable project documents: {unreadable_documents}"
    report: dict[str, object] = {
        "ok": ok,
        "config": config,
        "expected": expected,
        "effective": effective,
        "mismatched": mismatched,
        "unresolved": unresolved,
        "cleared": cleared,
        "model": model,
        "overlaid": overlaid,
        "detail": detail,
    }
    if record_error is not None:
        report["error"] = detail
    return report
