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
* only associated, nonempty ``tool`` results are folded and retired. Unmatched
  results retain their original ids as inert ``tool`` rows;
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
from collections import defaultdict
from dataclasses import dataclass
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
        if isinstance(name, str) and name.strip():
            return name
    name = entry.get("name")
    return name if isinstance(name, str) and name.strip() else None


def _call_source_id(entry: Any) -> str | None:
    if not isinstance(entry, dict):
        return None
    source_id = entry.get("id") or entry.get("tool_call_id")
    return source_id if isinstance(source_id, str) and source_id else None


@dataclass
class _CallSlot:
    """Keep even a nameless source position until results have been matched."""

    name: str | None
    source_id: str | None
    result: HermesMessage | None = None


def parse_calls(raw: str) -> list[_CallSlot]:
    """Read only identities, never arguments, preserving the source positions."""
    try:
        parsed = json.loads(raw)
    except (TypeError, ValueError) as exc:
        raise UnsupportedToolCalls("tool_calls is not valid JSON") from exc
    if not isinstance(parsed, list):
        raise UnsupportedToolCalls("tool_calls is not a JSON array")
    return [_CallSlot(_call_name(entry), _call_source_id(entry)) for entry in parsed]


# --------------------------------------------------------------------------- #
# result association
# --------------------------------------------------------------------------- #


def _associate(calls: list[_CallSlot], results: list[HermesMessage]) -> None:
    """Resolve one assistant batch, strongest evidence first, in source order.

    An explicit id or name cannot fall through to weaker evidence. Require a
    unique pair on both sides; duplicate labels are not an ordering guarantee.
    """
    by_id: dict[str, list[HermesMessage]] = defaultdict(list)
    by_name: dict[str, list[HermesMessage]] = defaultdict(list)
    unlabelled = []
    for result in results:
        if result.tool_call_id:
            by_id[result.tool_call_id].append(result)
        elif result.tool_name:
            by_name[result.tool_name].append(result)
        else:
            unlabelled.append(result)

    for match_ids, groups in ((True, by_id), (False, by_name)):
        candidates: dict[str, list[_CallSlot]] = defaultdict(list)
        for call in calls:
            key = call.source_id if match_ids else call.name
            if call.result is None and key:
                candidates[key].append(call)
        for key, rows in groups.items():
            if len(candidates[key]) != 1:
                continue
            call = candidates[key][0]
            compatible = [
                row for row in rows
                if not call.name or not row.tool_name or row.tool_name == call.name
            ]
            if len(compatible) == 1:
                call.result = compatible[0]

    # Old Hermes versions can omit both labels. Only a complete positional
    # sequence or a single remaining pair has a well-defined correspondence.
    remaining = [call for call in calls if call.result is None]
    if len(unlabelled) == len(remaining) and (
        len(remaining) == 1 or len(unlabelled) == len(results)
    ):
        for call, row in zip(remaining, unlabelled):
            call.result = row


# --------------------------------------------------------------------------- #
# session fold
# --------------------------------------------------------------------------- #


def _transcript_row(
    msg: HermesMessage,
    results: list[HermesMessage],
    session_id: str,
    warnings: list[str],
) -> tuple[EmittedRow | None, set[int]]:
    """Return the safe calling row and only the ids whose output it carries."""
    location = f"session {session_id} message {msg.id}"
    try:
        calls = parse_calls(msg.tool_calls or "")
        # Hermes can encode an ordinary answer with an empty call list.
        if not calls and not results and msg.content:
            return EmittedRow(msg.id, ASSISTANT_ROLE, msg.content, msg.timestamp), set()
    except UnsupportedToolCalls as exc:
        warnings.append(f"{location}: {exc}; the call was not imported")
        calls = []
    skipped = sum(call.name is None for call in calls)
    if skipped:
        warnings.append(
            f"{location}: {skipped} call entries had no usable name and were not imported"
        )
    _associate(calls, results)
    consumed: set[int] = set()
    entries: list[dict[str, Any]] = []
    for index, call in enumerate(calls):
        if call.name is None:
            continue
        entry: dict[str, Any] = {
            "name": call.name,
            "call_id": generate_tool_call_id(msg.id, index),
        }
        if call.result is None or not call.result.content or not call.result.content.strip():
            entry["result_missing"] = True
            if call.result is None:
                warnings.append(f"{location}: call {index + 1} has no matching result")
        else:
            entry["result_preview"] = truncate_preview(call.result.content)
            entry["result"] = truncate_middle(call.result.content)
            consumed.add(call.result.id)
        entries.append(entry)
    if not entries and not msg.content:
        return None, consumed
    # An unsupported declaration can still introduce the exchange. Keep its
    # prose in a zero-call envelope so only the actual answer closes the turn.
    payload = {"calls": entries, "assistant_text": msg.content} if msg.content else entries
    return EmittedRow(
        msg.id, TOOL_CALLS_ROLE, json.dumps(payload, ensure_ascii=False), msg.timestamp
    ), consumed


def fold_session_messages(
    messages: list[HermesMessage], session_id: str
) -> tuple[list[EmittedRow], list[int], list[str]]:
    """Fold one session's rows into LunarWing's durable shape.

    Returns rows to write, ids to retire (consumed results and obsolete raw
    assistant call JSON without usable prose), and value-free warnings.
    """
    rows: list[EmittedRow] = []
    retired: list[int] = []
    warnings: list[str] = []
    i = 0
    while i < len(messages):
        msg = messages[i]
        role = (msg.role or USER_ROLE).lower()
        if role != TOOL_ROLE and not (role == ASSISTANT_ROLE and msg.tool_calls):
            rows.append(EmittedRow(msg.id, role, msg.content or "", msg.timestamp))
            i += 1
            continue

        # Only the contiguous tool rows after this declaration can belong to it.
        # A new question, final answer or later declaration closes the batch.
        start = i if role == TOOL_ROLE else i + 1
        i = start
        while i < len(messages) and (messages[i].role or "").lower() == TOOL_ROLE:
            i += 1
        results = messages[start:i]
        consumed: set[int] = set()
        if role == ASSISTANT_ROLE:
            row, consumed = _transcript_row(msg, results, session_id, warnings)
            if row is None:
                # A pre-fix assistant row can expose raw arguments as an answer.
                retired.append(msg.id)
            else:
                rows.append(row)
        for result in results:
            location = f"session {session_id} message {result.id}"
            if result.id in consumed:
                retired.append(result.id)
            elif not result.content or not result.content.strip():
                warnings.append(f"{location}: empty tool result; prior output left untouched")
            else:
                warnings.append(
                    f"{location}: tool result has no matching call or is ambiguous; "
                    "kept as an unassociated tool row"
                )
                rows.append(EmittedRow(result.id, TOOL_ROLE, result.content, result.timestamp))
    return rows, retired, warnings
