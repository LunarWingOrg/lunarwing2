"""Render the "What stays behind" summary shared by every preview.

``inspect``, a dry-run ``import`` and the wizard used to report three
different things about the same home: the CLI printed the first twenty
warnings and dropped the rest, the wizard printed all of them, and neither
counted the data the importer does not carry at all (WI#1324). A home whose
schedules were silently dropped looked exactly like a home that never had
any, and a warning in position 21 vanished from the CLI entirely.

One renderer prints a headline, counts by category and a bounded list of
labels. Jobs use their positions in the source because Hermes can derive
display names from prompts.

What it never prints: prompts, delivery targets, headers, credentials, hook
bodies and media filenames. The scanner
(:mod:`hermes_kawarimi.leftovers_scan`) does not collect them, so this module
cannot leak them by accident. Media is therefore counted but never named:
a file name under ``pastes/`` or ``image_cache/`` is message text.

Names come from an untrusted home, so they are escaped before they reach the
markup-aware CLI printer; the wizard prints the same lines through a plain
printer that strips markup.
"""

from __future__ import annotations

import re

from hermes_kawarimi.leftovers_scan import Leftover, LeftoverInventory

HEADLINE = "What stays behind"

# rich treats [foo] as markup; a server or plugin name must not be able to
# inject styling, swallow a line, or make the printer raise.
_MARKUP = re.compile(r"[\[\]]")


def escape(name: str) -> str:
    """Make an untrusted source name safe to print through ``rich``."""
    return _MARKUP.sub(lambda match: "\\" + match.group(0), name)


def summary_line(inventory: LeftoverInventory | None) -> str:
    """The one-line headline, e.g. ``6 cron schedules · 1 MCP servers · …``."""
    if inventory is None:
        return "not scanned"
    present = inventory.present
    if not present:
        return "nothing found in the categories scanned"
    return " · ".join(item.headcount for item in present)


def leftover_lines(inventory: LeftoverInventory | None) -> list[str]:
    """Every report line for *inventory*, in a fixed order.

    Callers pass the result to their own output function, so the CLI's
    markup-aware ``out`` and the wizard's plain printer produce the same
    summary.
    """
    lines = [f"[bold]{HEADLINE}:[/bold] {summary_line(inventory)}"]
    if inventory is None:
        return lines
    for item in inventory.present:
        if item.items:
            lines.extend(_category_lines(item))
    lines.extend(_unreadable_lines(inventory))
    return lines


def _category_lines(item: Leftover) -> list[str]:
    """One counted line per category, plus its safe-to-print names."""
    lines = [f"  {item.count_line}", f"      {item.reason}"]
    for name in item.entries:
        lines.append(f"      - {escape(name)}")
    if item.key == "media":
        # Media is counted, never named: the file names are message text.
        lines.append("      (file names are not shown)")
    elif item.items > len(item.entries):
        lines.append(f"      … and {item.items - len(item.entries)} more")
    return lines


def _unreadable_lines(inventory: LeftoverInventory) -> list[str]:
    """Unreadable stores are a gap, never a zero — say so explicitly."""
    lines = []
    for item in inventory.all:
        if not item.unreadable:
            continue
        unit = "source or entry" if item.unreadable == 1 else "sources or entries"
        lines.append(f"  ! {item.label}: {item.unreadable} {unit} could not be read")
    lines.extend(f"  ! {escape(warning)}" for warning in inventory.warnings)
    return lines
