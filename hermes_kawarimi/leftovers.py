"""Render the "What stays behind" summary shared by every preview.

``inspect``, a dry-run ``import`` and the wizard used to report three
different things about the same home: the CLI printed the first twenty
warnings and dropped the rest, the wizard printed all of them, and neither
counted the data the importer does not carry at all (WI#1324). A home whose
schedules were silently dropped looked exactly like a home that never had
any.

One renderer fixes that. It prints a headline, one line per category that has
something in it, and — for the categories where names are safe — the names
themselves, so every job and every server is accounted for without the
operator having to open the source home.

What it never prints: prompts, delivery targets, headers, credentials, hook
bodies and media filenames. The scanner (:mod:`hermes_kawarimi.leftovers_scan`)
does not collect them, so this module cannot leak them by accident.
"""

from __future__ import annotations

from hermes_kawarimi.leftovers_scan import Leftover, LeftoverInventory

HEADLINE = "What stays behind"
EMPTY_LINE = "  nothing found — every source store this adapter knows about is carried"


def summary_line(inventory: LeftoverInventory | None) -> str:
    """The one-line headline, e.g. ``6 cron schedules · 1 MCP servers · …``."""
    if inventory is None:
        return "not scanned"
    present = inventory.present
    if not present:
        return "nothing found"
    return " · ".join(f"{item.items} {item.label}" for item in present)


def leftover_lines(inventory: LeftoverInventory | None) -> list[str]:
    """Every report line for *inventory*, in a fixed order.

    Callers pass the result to their own output function, so the CLI's
    markup-aware ``out`` and the wizard's plain printer produce the same
    summary.
    """
    if inventory is None:
        return [f"[bold]{HEADLINE}:[/bold] not scanned"]
    lines = [f"[bold]{HEADLINE}:[/bold] {summary_line(inventory)}"]
    if not inventory.present:
        lines.append(EMPTY_LINE)
        return lines
    for item in inventory.present:
        lines.extend(_category_lines(item))
    lines.extend(_unreadable_lines(inventory))
    return lines


def _category_lines(item: Leftover) -> list[str]:
    """One counted line per category, plus its safe-to-print names."""
    lines = [f"  {item.headcount} — {item.reason}"]
    for name in item.entries:
        lines.append(f"      - {name}")
    if item.items > len(item.entries):
        lines.append(f"      … and {item.items - len(item.entries)} more")
    return lines


def _unreadable_lines(inventory: LeftoverInventory) -> list[str]:
    """Unreadable stores are a gap, never a zero — say so explicitly."""
    lines = []
    for item in inventory.all:
        if not item.unreadable:
            continue
        lines.append(
            f"  ! {item.label}: {item.unreadable} entr(y/ies) could not be read "
            "and are not counted above"
        )
    lines.extend(f"  ! {warning}" for warning in inventory.warnings)
    return lines
