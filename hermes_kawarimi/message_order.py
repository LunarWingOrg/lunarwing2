"""Plan Hermes transcript repairs for PostgreSQL write_order and libSQL rowid."""

from __future__ import annotations

from collections import defaultdict

from hermes_kawarimi.model import MappedConversation, MappedMessage
from hermes_kawarimi.tool_transcript import ASSISTANT_ROLE, TOOL_CALLS_ROLE, TOOL_ROLE, USER_ROLE


def retired_row_ids(conv: MappedConversation) -> list[str]:
    """Ids of consumed results and obsolete raw call rows (WI#1263).

    Use the mapper's own ids to identify rows from earlier imports of the
    same source messages. The delete also checks the conversation id.
    """
    from hermes_kawarimi.mapper import message_row_id

    session_id = conv.metadata.get("hermes_session_id")
    if not session_id:
        return []
    return [message_row_id(session_id, mid) for mid in conv.retired_message_ids]


def _fit_message_orders(
    current: list[int], freed: list[int], lower: int, upper: int
) -> list[int]:
    """Keep source order within [lower, upper), reusing consumed result slots."""
    if lower <= current[0] and current[-1] < upper and current == sorted(current):
        return current
    if upper - lower < len(current):
        raise RuntimeError(
            "Cannot repair tied Hermes messages: no room without crossing a native "
            "message. Check the source timestamps before retrying the import."
        )
    slots = sorted(freed + [order for order in current if lower <= order < upper])
    if len(slots) >= len(current):
        return slots[:len(current)]

    # Without a result slot, use gaps near the existing rows. Cap each
    # position to leave space for all remaining rows before the next native
    # message. The leading interval may extend below the first identity.
    if slots:
        lower = max(lower, slots[0] - (len(current) - len(slots)))
    orders = []
    for index, order in enumerate(current):
        latest = upper - (len(current) - index)
        preferred = order if order < upper else lower
        target = max(lower, min(preferred, latest))
        orders.append(target)
        lower = target + 1
    return orders


def _messages_by_interval(
    group: list[tuple[MappedMessage, int]], anchors: dict[str, int], last_interval: int
) -> dict[int, list[tuple[MappedMessage, int]]]:
    """Keep each imported tool exchange in the interval containing its question."""
    # A newly restored call belongs with the preceding source row. A leading
    # omission has only the following row to anchor it. A fresh import appends.
    interval = next((anchors[msg.id] for msg, _ in group if msg.id in anchors), last_interval)
    intervals: dict[int, list[tuple[MappedMessage, int]]] = defaultdict(list)
    tool_exchange = False
    for index, (msg, order) in enumerate(group):
        position = anchors.get(msg.id, interval)
        if position < interval:
            raise RuntimeError("Cannot reorder tied Hermes messages across a native message")
        # A prior repair may already have displaced the source answer past a
        # native question. The original user → calls → answer sequence tells
        # us where it belongs. Stop at the first answer or unrelated row.
        if msg.role == USER_ROLE:
            tool_exchange = (
                msg.id in anchors
                and index + 1 < len(group)
                and group[index + 1][0].role == TOOL_CALLS_ROLE
            )
        elif tool_exchange and msg.role in (TOOL_CALLS_ROLE, TOOL_ROLE, ASSISTANT_ROLE):
            position = interval
            tool_exchange = msg.role != ASSISTANT_ROLE
        else:
            tool_exchange = False
        interval = position
        intervals[interval].append((msg, order))
    return intervals


def misordered_messages(
    group: list[tuple[MappedMessage, int]], prior: dict[str, int], retired: set[str]
) -> list[tuple[MappedMessage, int]]:
    """Plan moves only for imported rows, using the pre-import native boundaries."""
    imported = {msg.id for msg, _ in group}
    if len(imported) != len(group) or not imported.isdisjoint(retired):
        raise RuntimeError("Cannot reconcile duplicate Hermes message ids at a tied timestamp")
    # The snapshot is in database order. Native rows partition it into intervals;
    # a consumed result frees a slot only in its own interval.
    boundaries = []
    anchors = {}
    freed: dict[int, list[int]] = defaultdict(list)
    for key, order in prior.items():
        if key in imported:
            anchors[key] = len(boundaries)
        elif key in retired:
            freed[len(boundaries)].append(order)
        else:
            boundaries.append(order)

    moves = []
    intervals = _messages_by_interval(group, anchors, len(boundaries))
    for interval, rows in intervals.items():
        # Both backends use signed 64-bit positions. Exclude both native endpoints.
        lower = boundaries[interval - 1] + 1 if interval else -(1 << 63)
        upper = boundaries[interval] if interval < len(boundaries) else 1 << 63
        orders = _fit_message_orders([order for _, order in rows], freed[interval], lower, upper)
        for (msg, old), new in zip(rows, orders):
            if old != new:
                moves.append((msg, new))
    return moves
