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
lane config is a failure, and a session rooted in a workspace subdirectory is
walked from there too (``OPENCODE_SESSION_DIR``).

WI#1072: an explicit ``"baseURL": null`` in an entry *clears* the endpoint
instead of inheriting the parent document's. Upstream's ``mergeOverlay``
writes the ``null`` over the inherited value (``mergeRecord``,
``packages/core/src/aisdk-native.ts:37-50`` in the pinned v2.7.0 source), and
``Endpoint.merge``'s ``patch.baseURL ?? base.baseURL`` then falls back only
over a missing route default (``packages/ai/src/route/endpoint.ts:44``), so
the provider is left with no endpoint at all. A present null is therefore
scored ``unresolved`` and reported as cleared, never as inherited.

Reads go through a tiny protocol so the same logic serves the local filesystem,
a live container (mt-admin's remote smoke) and test fixtures.

WI#1071: the fail-closed rule covers the discovered project documents too, not
only the config and the boot record. A document the walk finds but cannot read
(a 0600 file owned by the other split uid, a planted FIFO, one bad byte) may
carry a repointing provider that never reaches ``effective``, so it fails
instead of decorating a passing line. ``exists`` is the separate protocol
answer that tells "present but unreadable" apart from "absent".

WI#1080: project documents are parsed in the dialect upstream parses them in —
``jsonc-parser`` with ``allowTrailingComma`` — so a comment or a trailing comma
is an override, not an unreadable document. Without that, folding documents
into ``ok`` alone would false-409 every legitimate ``.jsonc``.

WI#1084: the allowances must be a subset of upstream's, not a superset. An
unterminated block comment (blanked to EOF), a bare ``NaN``/``Infinity``
(Python's scanner accepts them) and a degenerate ``{,}`` (the comma stripper
dropped it) all parse here while ``jsonc-parser`` rejects the whole document.
A document that *repairs* a drift then counted as valid although the real
server ignores it, so the detector answered ok=True on a live drift. Each is
now rejected like any other syntax error.

WI#1088: scope and merge order match upstream's. The walk is the session
chain alone — ``fs.up`` from ``location.directory`` reads no child or sibling
directory (``packages/core/src/config/discovery.ts:107`` at the pinned v2.7.0
ref), and this lane never sets ``OPENCODE_SESSION_DIR``, so a workspace child
upstream never loads is no longer read (a false 409). Documents then merge as
``[...explicit, ...direct, ...project]`` (``packages/core/src/config.ts``):
every ``opencode.json``/``opencode.jsonc`` first, then every ``.opencode``
directory's files, so a ``.opencode`` document outranks a nearer direct one.
The previous depth-only sort let a deeper direct file win (a false 200: the
drifted endpoint was the one the server actually uses).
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


def _ancestors(workspace: Path, limit: int = WALK_DEPTH) -> list[Path]:
    return [workspace, *workspace.parents][:limit]


def _document_class(relative: str) -> int:
    """Merge class of a project document: 0 direct, 1 ``.opencode``.

    Upstream loads ``[...explicit, ...direct, ...projectSupplementary]``
    (``packages/core/src/config.ts`` at the pinned v2.7.0 ref): every
    ``opencode.json``/``opencode.jsonc`` first, then every ``.opencode``
    directory's documents. A ``.opencode`` document therefore outranks a
    direct one regardless of depth (WI#1088), so the class is the first sort
    term and depth only orders within a class.
    """
    return 1 if relative.startswith(".opencode/") else 0


def _search_dirs(env: dict[str, str]) -> list[Path]:
    """Every directory a project document may live in, outermost first.

    Upstream starts at the session directory (``location.directory``) and walks
    up with ``fs.up`` (``packages/core/src/config/discovery.ts`` at the pinned
    ref); it reads no child or sibling directory. Sessions created by this lane
    root at the workspace, so the workspace chain is the default;
    ``OPENCODE_SESSION_DIR`` carries a deeper session workdir when one is
    known. WI#1088: the workspace-child union is gone — a document planted in
    an untracked task directory is never read by the server, so reading it
    here only produced false 409s.
    """
    workspace = Path(env.get("WORKSPACE_ROOT") or DEFAULT_WORKSPACE)
    session = Path(env.get("OPENCODE_SESSION_DIR") or workspace)
    directories = set(_ancestors(session)) | set(_ancestors(workspace))
    return sorted(directories, key=lambda directory: (len(directory.parts), str(directory)))


def _documents(reader: Reader, env: dict[str, str]) -> tuple[list[str], list[str]]:
    """Project documents in upstream's merge order, later entries winning.

    Returns ``(regular, not_regular)``. ``not_regular`` holds paths that exist
    but are not regular files (a planted FIFO/socket/device, or a directory
    where a document belongs): they are reported without being opened, because
    opening a FIFO blocks with no timeout (WI#1047). A reader that cannot
    answer ``exists`` (WI#1071) only ever produces ``regular`` entries.

    WI#1088: documents sort by class before depth — every direct file first,
    then every ``.opencode`` document — matching upstream's
    ``[...direct, ...projectSupplementary]`` load order, with the nearest
    directory winning inside a class.
    """
    found: list[str] = []
    not_regular: list[str] = []
    seen: set[str] = set()
    candidates: list[tuple[int, int, str]] = []
    for directory in _search_dirs(env):
        for relative in PROJECT_DOCUMENTS:
            candidate = f"{directory}/{relative}"
            if candidate in seen:
                continue
            seen.add(candidate)
            candidates.append((_document_class(relative), len(Path(candidate).parts), candidate))
    candidates.sort()
    for _, _, candidate in candidates:
        if reader.is_file(candidate):
            found.append(candidate)
        elif reader.exists(candidate):
            not_regular.append(candidate)
    return found, not_regular


class _InvalidDocument(ValueError):
    """A shape strict JSON rejects but a stripped parse would accept (WI#1084).

    Carries a 1-based position when the rejecting check knows one. The
    message is the reason; ``_load`` formats both into the report.
    """

    def __init__(self, message: str, lineno: int | None = None,
                 colno: int | None = None) -> None:
        super().__init__(message)
        self.lineno = lineno
        self.colno = colno


def _position(text: str, index: int) -> tuple[int, int]:
    """The 1-based ``(line, column)`` of ``index`` in ``text``."""
    return text.count("\n", 0, index) + 1, index - text.rfind("\n", 0, index)


def _strip_jsonc(text: str) -> str:
    """Blank ``//`` and ``/* */`` comments, preserving offsets and newlines.

    WI#1080: upstream reads every config source, this lane's project documents
    included, with ``jsonc-parser``'s ``parse(text, errors, {allowTrailingComma:
    true})`` (``packages/core/src/config.ts`` at the pinned v2.7.0 ref), so a
    document with a comment or a trailing comma is valid upstream. Strict
    ``json.loads`` rejected both, and a document the detector could not parse
    was scored as if absent — the same failure the ``Unreadable`` docstring
    forbids.

    Comments are replaced by spaces rather than removed so the offsets, and
    therefore :class:`json.JSONDecodeError`'s ``lineno``/``colno``, still point
    at the original line and column. A ``//`` or ``/*`` inside a string literal
    is left alone by tracking the escapes that open and close one.

    WI#1084: an unterminated ``/*`` is a hard error instead of being blanked to
    EOF. ``jsonc-parser`` rejects the document (``InvalidCommentToken`` at the
    marker), so blanking it made the rest of a complete document parse and a
    repairing overlay count where upstream would drop the document.
    """
    out: list[str] = []
    index, length = 0, len(text)
    in_string = False
    while index < length:
        char = text[index]
        if in_string:
            out.append(char)
            if char == "\\" and index + 1 < length:
                out.append(text[index + 1])
                index += 2
                continue
            if char == '"':
                in_string = False
            index += 1
            continue
        if char == '"':
            in_string = True
            out.append(char)
            index += 1
            continue
        if text.startswith("//", index):
            # jsonc-parser ends a line comment at CR or LF; blanking to EOF on
            # a CR-only file would swallow the rest of a document upstream
            # reads.
            line_ends = (text.find("\n", index), text.find("\r", index), length)
            end = min(position for position in line_ends if position != -1)
            out.extend(" " * (end - index))
            index = end
            continue
        if text.startswith("/*", index):
            end = text.find("*/", index + 2)
            if end == -1:
                raise _InvalidDocument("unterminated block comment", *_position(text, index))
            end += 2
            # Keep the span's newlines so line numbers survive the blanking.
            out.extend(char if char == "\n" else " " for char in text[index:end])
            index = end
            continue
        out.append(char)
        index += 1
    return "".join(out)


def _strip_trailing_commas(text: str) -> str:
    """Drop a comma that sits before ``}``/``]`` with only whitespace between.

    ``jsonc-parser``'s ``allowTrailingComma`` option does exactly this and
    nothing more (``packages/core/src/config.ts``), so the strict ``json.loads``
    that follows still rejects every other syntax error. Differential-tested
    against the pinned ``jsonc-parser`` 3.3.1 on comments in strings, escaped
    quotes, both comment forms and trailing commas.

    WI#1084: the comma is only dropped when a value precedes it in the
    container. The degenerate ``{,}``/``[,]`` carries no value, and
    ``jsonc-parser`` rejects it with ``ValueExpected``; the earlier stripper
    dropped the comma and let the document parse, which is the false-pass
    direction this module must not take.
    """
    out: list[str] = []
    index, length = 0, len(text)
    in_string = False
    while index < length:
        char = text[index]
        if in_string:
            out.append(char)
            if char == "\\" and index + 1 < length:
                out.append(text[index + 1])
                index += 2
                continue
            if char == '"':
                in_string = False
            index += 1
            continue
        if char == '"':
            in_string = True
            out.append(char)
        elif char == ",":
            look = index + 1
            while look < length and text[look] in " \t\r\n":
                look += 1
            previous = index - 1
            while previous >= 0 and text[previous] in " \t\r\n":
                previous -= 1
            has_value = previous >= 0 and text[previous] not in "{[,"
            if look < length and text[look] in "}]" and has_value:
                index += 1
                continue
            out.append(char)
        else:
            out.append(char)
        index += 1
    return "".join(out)


def _reject_constant(name: str) -> None:
    """Reject what Python's scanner accepts and ``jsonc-parser`` does not.

    ``json.loads`` parses bare ``NaN``, ``Infinity`` and ``-Infinity``; strict
    JSON and ``jsonc-parser`` answer ``InvalidSymbol`` (WI#1084). A document
    carrying one is ignored upstream, so it must not repair the endpoint here.
    """
    raise _InvalidDocument(f"{name} is not a JSON value")


def _load(reader: Reader, document: str) -> tuple[dict[str, object] | None, str | None]:
    """Parse a config document, or say why it could not be parsed.

    ``None``/``None`` means absent or unreadable. An unparseable document is an
    error rather than an empty provider set: folding it into ``{}`` scored a
    truncated write as a match (WI#1046 addendum).

    The dialect is the upstream one (WI#1080): ``jsonc-parser`` with
    ``allowTrailingComma``. ``_strip_jsonc`` and ``_strip_trailing_commas``
    apply the two allowances and strict ``json.loads`` remains the validator,
    so a genuinely malformed document still errors. WI#1084: the allowances
    reject exactly what upstream rejects too — an unterminated block comment,
    the ``NaN``/``Infinity`` literals Python's scanner would otherwise take,
    and a degenerate ``{,}`` — so a document upstream ignores cannot pass.
    """
    raw = reader.read_text(document)
    if raw is None:
        return None, None
    try:
        parsed = json.loads(
            _strip_trailing_commas(_strip_jsonc(raw)), parse_constant=_reject_constant
        )
    except json.JSONDecodeError as exc:
        return None, f"not valid JSON ({exc.lineno}:{exc.colno})"
    except _InvalidDocument as exc:
        if exc.lineno is not None:
            return None, f"not valid JSON ({exc.lineno}:{exc.colno})"
        return None, f"not valid JSON ({exc})"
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
    """The folded provider endpoints, cleared ids and unscorable documents.

    Later documents apply over earlier ones, matching upstream's merge order.
    A string endpoint replaces the inherited one; a present ``None`` records a
    clear; an entry that names no endpoint inherits (``setdefault``). A
    document the walk found but could not read is recorded in ``unreadable``:
    its overrides never reach ``urls``, so it cannot be allowed to pass
    (WI#1071), and ``applied`` lists only the documents that did reach them.
    """

    def __init__(self) -> None:
        self.urls: dict[str, str | None] = {}
        self.cleared: set[str] = set()
        self.unreadable: list[str] = []
        self.applied: list[str] = []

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


def _document_error(document: str, error: str) -> str:
    """One report entry, without repeating a path the reader message has."""
    return error if document in error else f"{document}: {error}"


def _fold(reader: Reader, parsed: dict[str, object],
          regular: list[str], not_regular: list[str]) -> tuple[_Effective, object]:
    """Apply the lane config then every document; return endpoints and model.

    A document that is discovered but cannot be scored — a planted non-regular
    path, a read failure, a malformed body — supplies nothing and is recorded
    in ``state.unreadable`` rather than failing the fold outright, so a drift
    and an unreadable document are named together. A ``model`` selection from
    a later *readable* document wins.
    """
    state = _Effective()
    state.apply(_providers(parsed))
    model = _model_provider(parsed.get("model"))
    state.unreadable.extend(
        _document_error(document, "not a regular file") for document in not_regular
    )
    for document in regular:
        try:
            document_parsed, document_error = _load(reader, document)
        except Unreadable as exc:
            document_parsed, document_error = None, str(exc)
        if document_parsed is None:
            if document_error is not None:
                state.unreadable.append(_document_error(document, document_error))
            continue
        state.applied.append(document)
        state.apply(_providers(document_parsed))
        selected = _model_provider(document_parsed.get("model"))
        if selected is not None:
            model = selected
    return state, model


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

    WI#1071: that applies to the discovered project documents as well. A
    document the walk finds but cannot read may carry a repointing provider
    that never reaches ``effective``, so it fails like an unreadable config; a
    document that is simply absent still does not fail.

    WI#1080: "cannot read" is not "cannot parse a comment". Documents are
    parsed in upstream's dialect (``jsonc-parser`` with ``allowTrailingComma``),
    so a ``//`` comment or a trailing comma is an override; a genuine syntax
    error is still an unreadable document.

    WI#1084: the allowances are a subset of upstream's. An unterminated block
    comment, a bare ``NaN``/``Infinity`` and a degenerate ``{,}`` are syntax
    errors like any other, so a document upstream ignores never repairs a
    drift here.
    """
    reader = reader or LocalReader()
    config = config_path(env)
    try:
        parsed, error = _load(reader, config)
    except Unreadable as exc:
        parsed, error = None, str(exc)
    if parsed is None:
        if error is not None:
            detail = f"config {config} is unreadable: {_document_error(config, error)}"
        else:
            detail = f"config {config} is missing"
        return {"ok": False, "config": config, "error": detail, "detail": detail}
    regular, not_regular = _documents(reader, env)
    state, model = _fold(reader, parsed, regular, not_regular)
    effective = state.urls
    cleared = state.still_cleared()
    unreadable_documents = state.unreadable
    overlaid = state.applied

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
    comparison = _detail(mismatched, unresolved, unknown_model, expected, effective, cleared)
    # The failing rung goes first; the comparison follows only when it says
    # something beyond "matches", so no fact is lost (WI#1071).
    spread = comparison if comparison != "baseURL matches the rendered endpoint" else ""
    if record_error is not None:
        detail = (
            f"rendered endpoint record {record_path} is unreadable: "
            f"{_document_error(record_path, record_error)}"
        )
        if spread:
            detail += f"; {spread}"
        if unreadable_documents:
            detail += f"; project documents unreadable: {unreadable_documents}"
    elif unreadable_documents:
        detail = f"project documents unreadable: {unreadable_documents}"
        if spread:
            detail += f"; {spread}"
    else:
        detail = comparison
    if overlaid:
        detail += f"; project documents: {overlaid}"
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
    elif unreadable_documents:
        report["error"] = f"project documents unreadable: {unreadable_documents}"
    return report
