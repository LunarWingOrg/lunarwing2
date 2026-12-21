"""Imported Hermes tool-call transcripts (WI#1263).

Hermes records a turn that calls tools as an assistant row whose ``tool_calls``
column holds the call list, followed by one ``tool`` row per result. LunarWing's
durable shape is different: one ``role="tool_calls"`` row holding a JSON array
of call summaries, followed by the assistant row that carries the final answer
(``ic/src/agent/thread_ops.rs::persist_tool_calls``).

Mapping source rows one-to-one loses the call — the old mapper coalesced
``content`` *or* ``tool_calls`` into the single ``conversation_messages.content``
column — and it made the raw call JSON surface as a separate assistant reply.
This module folds a session's rows into LunarWing's own shape instead:

* a calling assistant row becomes ONE ``tool_calls`` row, keyed by the source
  message id so a re-import updates that row in place;
* the ``tool`` rows that follow are folded into that row's call entries and are
  not written at all — their ids are reported as retired so the loader can drop
  rows an earlier import already wrote;
* assistant prose that accompanied the call is preserved on the same row, in an
  envelope, never as a second assistant answer.

Call arguments are deliberately NOT persisted: LunarWing's own writer does not
store them either, and imported rows must not widen that. Results follow the
native truncation budgets.

Warnings never carry arguments or result values — only the session id, the
source message id and the shape that could not be imported.
"""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from typing import Any

from hermes_kawarimi.model import HermesMessage

USER_ROLE = "user"
ASSISTANT_ROLE = "assistant"
TOOL_ROLE = "tool"
TOOL_CALLS_ROLE = "tool_calls"

# Mirrors ic/src/agent/thread_ops.rs::persist_tool_calls.
PREVIEW_BYTES = 500
RESULT_BYTES = 1000
ERROR_BYTES = 200

_MIDDLE_MARKER = "\n... [output truncated to {max} bytes, middle elided] ...\n"
_BASE62 = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"


class UnsupportedToolCalls(Exception):
    """The ``tool_calls`` column is not a JSON array of named calls."""


@dataclass
class EmittedRow:
    """One ``conversation_messages`` row the mapper should write."""

    source_id: int
    role: str
    content: str
    timestamp: float


class _Row:
    """A row under construction; a transcript row renders late."""

    __slots__ = ("source_id", "role", "timestamp", "content", "entries", "text")

    def __init__(
        self,
        source_id: int,
        role: str,
        timestamp: float,
        content: str = "",
        entries: list[dict[str, Any]] | None = None,
        text: str | None = None,
    ) -> None:
        self.source_id = source_id
        self.role = role
        self.timestamp = timestamp
        self.content = content
        self.entries = entries
        self.text = text

    def render(self) -> str:
        if self.entries is None:
            return self.content
        if self.text:
            return json.dumps(
                {"calls": self.entries, "assistant_text": self.text},
                ensure_ascii=False,
            )
        return json.dumps(self.entries, ensure_ascii=False)

    def emit(self) -> EmittedRow:
        return EmittedRow(self.source_id, self.role, self.render(), self.timestamp)


# --------------------------------------------------------------------------- #
# truncation (ports of ic/src/channels/web/util.rs)
# --------------------------------------------------------------------------- #


def _is_boundary(raw: bytes, index: int) -> bool:
    return index <= 0 or index >= len(raw) or (raw[index] & 0xC0) != 0x80


def _floor_boundary(raw: bytes, index: int) -> int:
    while index > 0 and not _is_boundary(raw, index):
        index -= 1
    return index


def _ceil_boundary(raw: bytes, index: int) -> int:
    while index < len(raw) and not _is_boundary(raw, index):
        index += 1
    return index


def truncate_preview(text: str, max_bytes: int = PREVIEW_BYTES) -> str:
    """Head-only truncation, re-closing a cut ``<tool_output>`` element."""
    raw = text.encode("utf-8")
    if len(raw) <= max_bytes:
        return text
    end = _floor_boundary(raw, max_bytes)
    result = raw[:end].decode("utf-8") + "..."
    if text.startswith("<tool_output") and not result.endswith("</tool_output>"):
        result += "\n</tool_output>"
    return result


def truncate_middle(text: str, max_bytes: int = RESULT_BYTES) -> str:
    """Head+tail truncation; list-tool envelopes keep their trailing cursor."""
    raw = text.encode("utf-8")
    if len(raw) <= max_bytes:
        return text
    marker = _MIDDLE_MARKER.format(max=max_bytes)
    keep = max_bytes - len(marker.encode("utf-8"))
    if keep < 2:
        return marker[:max_bytes]
    head = _floor_boundary(raw, keep // 2)
    tail = _ceil_boundary(raw, len(raw) - (keep - keep // 2))
    return raw[:head].decode("utf-8") + marker + raw[tail:].decode("utf-8")


def generate_tool_call_id(seed_a: int, seed_b: int) -> str:
    """Port of ``llm::generate_tool_call_id`` — 9 base-62 chars.

    Imported rows are replayed into provider context, and some providers
    (Mistral) reject any other tool-call id shape.
    """
    combined = (seed_a * 6364136223846793005 + seed_b) & 0xFFFFFFFFFFFFFFFF
    digits = ["0"] * 9
    for position in range(8, -1, -1):
        digits[position] = _BASE62[combined % 62]
        combined //= 62
    return "".join(digits)


# --------------------------------------------------------------------------- #
# call parsing
# --------------------------------------------------------------------------- #


def _call_name(entry: Any) -> str | None:
    if not isinstance(entry, dict):
        return None
    function = entry.get("function")
    if isinstance(function, dict):
        name = function.get("name")
        if isinstance(name, str) and name:
            return name
    name = entry.get("name")
    return name if isinstance(name, str) and name else None


def _call_source_id(entry: dict[str, Any]) -> str | None:
    source_id = entry.get("id") or entry.get("tool_call_id")
    return source_id if isinstance(source_id, str) and source_id else None


def parse_calls(raw: str) -> tuple[list[dict[str, Any]], int]:
    """Parse the ``tool_calls`` column.

    Returns the usable entries and how many entries carried no usable name.
    Raises :class:`UnsupportedToolCalls` when the column is not a JSON array.
    """
    try:
        parsed = json.loads(raw)
    except (TypeError, ValueError) as exc:
        raise UnsupportedToolCalls("tool_calls is not valid JSON") from exc
    if not isinstance(parsed, list):
        raise UnsupportedToolCalls("tool_calls is not a JSON array")
    usable: list[dict[str, Any]] = []
    skipped = 0
    for entry in parsed:
        if _call_name(entry) is None:
            skipped += 1
            continue
        usable.append(entry)
    return usable, skipped


# --------------------------------------------------------------------------- #
# result association
# --------------------------------------------------------------------------- #


@dataclass
class _PendingCall:
    source_call_id: str | None
    entry: dict[str, Any] = field(default_factory=dict)


def _match_pending(
    pending: list[_PendingCall], msg: HermesMessage
) -> _PendingCall | None:
    if msg.tool_call_id:
        for call in pending:
            if call.source_call_id == msg.tool_call_id:
                return call
    if msg.tool_name:
        for call in pending:
            if call.entry.get("name") == msg.tool_name:
                return call
    return pending[0] if pending else None


def _attach_result(
    pending: list[_PendingCall],
    msg: HermesMessage,
    session_id: str,
    warnings: list[str],
) -> None:
    call = _match_pending(pending, msg)
    if call is None:
        warnings.append(
            f"session {session_id} message {msg.id}: tool result has no "
            "matching call and was not imported"
        )
        return
    pending.remove(call)
    if not msg.content:
        warnings.append(
            f"session {session_id} message {msg.id}: tool result row was "
            "empty and could not be associated with its call"
        )
        return
    call.entry["result_preview"] = truncate_preview(msg.content, PREVIEW_BYTES)
    call.entry["result"] = truncate_middle(msg.content, RESULT_BYTES)


# --------------------------------------------------------------------------- #
# session fold
# --------------------------------------------------------------------------- #


def _transcript_row(
    msg: HermesMessage,
    session_id: str,
    pending: list[_PendingCall],
    warnings: list[str],
) -> _Row | None:
    """A calling assistant row, or ``None`` when nothing can be imported."""
    try:
        calls, skipped = parse_calls(msg.tool_calls or "")
    except UnsupportedToolCalls as exc:
        warnings.append(
            f"session {session_id} message {msg.id}: {exc}; the call was not "
            "imported"
        )
        return _Row(msg.id, ASSISTANT_ROLE, msg.timestamp, msg.content or "") if (
            msg.content
        ) else None
    if skipped:
        warnings.append(
            f"session {session_id} message {msg.id}: {skipped} call entries "
            "had no usable name and were not imported"
        )
    if not calls:
        return _Row(msg.id, ASSISTANT_ROLE, msg.timestamp, msg.content or "")

    entries: list[dict[str, Any]] = []
    for index, call in enumerate(calls):
        entry = {
            "name": _call_name(call),
            "call_id": generate_tool_call_id(msg.id, index),
        }
        entries.append(entry)
        pending.append(_PendingCall(_call_source_id(call), entry))
    return _Row(
        msg.id,
        TOOL_CALLS_ROLE,
        msg.timestamp,
        entries=entries,
        text=msg.content or None,
    )


def fold_session_messages(
    messages: list[HermesMessage], session_id: str
) -> tuple[list[EmittedRow], list[int], list[str]]:
    """Fold one session's rows into LunarWing's durable shape.

    Returns the rows to write, the source ids that must no longer exist
    (consumed ``tool`` rows), and warnings.
    """
    rows: list[_Row] = []
    retired: list[int] = []
    warnings: list[str] = []
    pending: list[_PendingCall] = []

    for msg in messages:
        role = (msg.role or USER_ROLE).lower()
        if role == TOOL_ROLE:
            _attach_result(pending, msg, session_id, warnings)
            retired.append(msg.id)
            continue
        if role == ASSISTANT_ROLE and msg.tool_calls:
            row = _transcript_row(msg, session_id, pending, warnings)
            if row is None:
                # Nothing importable survived; an earlier import may still own
                # this id, so retire it rather than leave the old raw row.
                retired.append(msg.id)
            else:
                rows.append(row)
            continue
        rows.append(_Row(msg.id, role, msg.timestamp, msg.content or ""))

    return [row.emit() for row in rows], retired, warnings
