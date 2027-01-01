"""Inventory what a Hermes home holds that this adapter does not carry.

The importer is deliberately partial: memory documents, conversations, jobs,
secrets, settings and skills are mapped, and everything else in the home is
left where it is. That used to be invisible. A home whose schedules, MCP
servers or attachment media were dropped reported exactly the same numbers as
a home that never had any, so a migration could look complete while the agent
stopped doing its daily work (WI#1324).

This module is the read-only half of the fix. It never copies, executes or
activates anything: it counts what is there and says, in one place, why it is
not coming along. Three rules keep the summary safe to print:

* **Counts, not contents.** Prompts, delivery targets, headers, credentials,
  hook bodies and media bytes never reach a report line.
* **Unreadable is not empty.** A store that exists but cannot be read is a
  counted gap in its own right, never a silent zero.
* **Names are structure, not secrets.** A schedule name, an MCP server name or
  a plugin directory name is safe to print; a path inside ``pastes/`` or
  ``image_cache/`` is not, because those names are message text.

The renderer (:mod:`hermes_kawarimi.leftovers`) turns the inventory into report
lines so ``inspect``, a dry-run ``import`` and the wizard all say the same
thing.
"""

from __future__ import annotations

import json
import os
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

# Media directories whose files past messages point at by name. Their contents
# are never carried, so a reference that survives in an imported message is a
# dead pointer; the count is what the report needs, not the names.
MEDIA_DIRS = ("pastes", "image_cache", "audio_cache")

# Directories holding behaviour or per-plugin state that the importer refuses
# to run or read. Inventoried only: a hook is code, and running an imported
# home's shell scripts as root is not a decision this adapter makes.
BEHAVIOUR_DIRS = ("hooks", "plugin-data")

# Bounds so a hostile or merely enormous home cannot stall the report.
MAX_LISTED = 25
MAX_WALK_ENTRIES = 200_000


@dataclass
class Leftover:
    """One category of source data the import does not carry.

    ``entries`` are safe-to-print names (a schedule name, a server name, a
    plugin directory). ``items`` is the authoritative count and may exceed
    ``len(entries)`` — every name is accounted for even when only some are
    listed. ``unreadable`` separates "could not be read" from "read, and it
    was empty", which the report must never conflate.

    ``carried`` and ``follow_up`` word the counted line: nothing in this
    module is ever activated, copied, registered or executed, so the count of
    what *was* handled is always zero and saying so is the point.
    """

    key: str
    label: str
    reason: str
    carried: str = "handled"
    follow_up: str = "need review"
    items: int = 0
    unreadable: int = 0
    entries: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)

    @property
    def present(self) -> bool:
        return self.items > 0 or self.unreadable > 0

    def add_entry(self, name: str) -> None:
        """Count one named item, listing it only while there is room."""
        self.items += 1
        if len(self.entries) < MAX_LISTED:
            self.entries.append(name)

    @property
    def headcount(self) -> str:
        """``"6 cron schedules"`` — the count that a report line leads with."""
        return f"{self.items} {self.label}"

    @property
    def count_line(self) -> str:
        """``"6 cron schedules found · 0 activated · 6 need review"``."""
        return (
            f"{self.items} {self.label} found · 0 {self.carried} · "
            f"{self.items} {self.follow_up}"
        )


@dataclass
class LeftoverInventory:
    """Everything one Hermes home holds that the import leaves behind."""

    schedules: Leftover = field(
        default_factory=lambda: Leftover(
            key="schedules",
            label="cron schedules",
            reason="no LunarWing routine is created; re-create each job in the tenant",
            carried="activated",
            follow_up="need review",
        )
    )
    mcp_servers: Leftover = field(
        default_factory=lambda: Leftover(
            key="mcp_servers",
            label="MCP servers",
            reason="not registered; set each one up by hand in the tenant",
            carried="registered",
            follow_up="need manual setup",
        )
    )
    media: Leftover = field(
        default_factory=lambda: Leftover(
            key="media",
            label="attachment media files",
            reason="not copied; references in imported messages will not resolve",
            carried="copied",
            follow_up="need re-linking",
        )
    )
    hooks: Leftover = field(
        default_factory=lambda: Leftover(
            key="hooks",
            label="hooks",
            reason="inventoried only; no imported script is executed",
            carried="executed",
            follow_up="need review",
        )
    )
    plugin_data: Leftover = field(
        default_factory=lambda: Leftover(
            key="plugin_data",
            label="plugin data entries",
            reason="per-plugin stores are not read",
            carried="read",
            follow_up="need review",
        )
    )

    @property
    def all(self) -> tuple[Leftover, ...]:
        return (self.schedules, self.mcp_servers, self.media, self.hooks, self.plugin_data)

    @property
    def present(self) -> tuple[Leftover, ...]:
        return tuple(item for item in self.all if item.present)

    @property
    def total(self) -> int:
        return sum(item.items for item in self.all)

    @property
    def unreadable(self) -> int:
        return sum(item.unreadable for item in self.all)

    @property
    def warnings(self) -> list[str]:
        return [w for item in self.all for w in item.warnings]


# --------------------------------------------------------------------------- #
# Reading
# --------------------------------------------------------------------------- #


def read_leftovers(home: Path, config: dict[str, Any] | None = None) -> LeftoverInventory:
    """Inventory *home*'s unmapped data. Read-only; never raises on bad input.

    *config* is the already-parsed ``config.yaml`` mapping (MCP declarations
    live there); an empty mapping just means no MCP section was found.
    """
    inventory = LeftoverInventory()
    if not home.is_dir():
        return inventory
    _read_schedules(home, inventory.schedules)
    _read_mcp_servers(config or {}, inventory.mcp_servers)
    _count_media(home, inventory.media)
    _count_behaviour(home, BEHAVIOUR_DIRS[0], inventory.hooks)
    _count_behaviour(home, BEHAVIOUR_DIRS[1], inventory.plugin_data)
    return inventory


def _read_schedules(home: Path, out: Leftover) -> None:
    """Count ``cron/jobs.json`` without reading a prompt or a destination."""
    path = home / "cron" / "jobs.json"
    if not path.is_file():
        return
    try:
        raw = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        out.unreadable += 1
        out.warnings.append(f"cron/jobs.json could not be read: {exc}")
        return
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        out.unreadable += 1
        out.warnings.append(f"cron/jobs.json is not valid JSON: {exc}")
        return
    _count_schedules(data, out)


def _count_schedules(data: object, out: Leftover) -> None:
    """Accept every shape Hermes has used for the job list."""
    if isinstance(data, list):
        for index, entry in enumerate(data):
            _add_schedule(entry, index, out)
        return
    if isinstance(data, dict):
        # Either a mapping of id -> job, or a wrapper holding the list.
        nested = data.get("jobs")
        if isinstance(nested, (list, dict)):
            _count_schedules(nested, out)
            return
        for key, entry in data.items():
            _add_schedule(entry, key, out)
        return
    out.unreadable += 1
    out.warnings.append("cron/jobs.json holds neither a list nor an object")


def _add_schedule(entry: object, fallback: object, out: Leftover) -> None:
    """Count one job and keep only a display name for it."""
    if not isinstance(entry, dict):
        out.unreadable += 1
        out.warnings.append(f"cron/jobs.json entry {fallback!r} is not an object")
        return
    out.add_entry(_schedule_name(entry, fallback))


def _schedule_name(entry: dict[str, Any], fallback: object) -> str:
    for key in ("name", "id", "slug", "title"):
        value = entry.get(key)
        if isinstance(value, (str, int)) and str(value).strip():
            return str(value).strip()[:120]
    return f"job {fallback}"[:120]


def _read_mcp_servers(config: dict[str, Any], out: Leftover) -> None:
    """Count ``mcp_servers:`` declarations by server name only.

    The block survives the import as reference data inside
    ``imported/hermes-config.json``; no server is registered, so the report
    has to name the gap. Command lines, arguments, URLs and headers are never
    printed — they routinely carry credentials.
    """
    block = config.get("mcp_servers")
    if block is None:
        return
    if isinstance(block, dict):
        for name in sorted(block, key=str):
            out.add_entry(str(name)[:120])
        return
    if isinstance(block, list):
        for index, entry in enumerate(block):
            name = entry.get("name") if isinstance(entry, dict) else None
            out.add_entry(str(name).strip()[:120] if name else f"server {index}")
        return
    out.unreadable += 1
    out.warnings.append("config.yaml mcp_servers is neither a mapping nor a list")


def _count_media(home: Path, out: Leftover) -> None:
    """Count files under the media caches; names stay out of the report."""
    for name in MEDIA_DIRS:
        directory = home / name
        if not directory.is_dir():
            continue
        files, unreadable, warning = _count_files(directory)
        out.items += files
        out.unreadable += unreadable
        if warning:
            out.warnings.append(f"{name}/: {warning}")


def _count_behaviour(home: Path, name: str, out: Leftover) -> None:
    """Count entries directly inside ``hooks/`` or ``plugin-data/``.

    Only the top level is listed: a plugin's own tree can hold anything, and
    its file names are that plugin's business, not the report's.
    """
    directory = home / name
    if not directory.is_dir():
        return
    try:
        with os.scandir(directory) as scan:
            entries = sorted(scan, key=lambda entry: entry.name)
    except OSError as exc:
        out.unreadable += 1
        out.warnings.append(f"{name}/ could not be listed: {exc}")
        return
    for entry in entries:
        out.add_entry(entry.name[:120])


def _count_files(directory: Path) -> tuple[int, int, str]:
    """Return ``(files, unreadable, warning)`` for a media cache tree.

    A subtree that cannot be opened is counted as unreadable rather than
    skipped, so a partly unreadable cache never reports as a smaller one.
    """
    files = 0
    problems: list[OSError] = []
    for _folder, _dirs, names in os.walk(directory, onerror=problems.append):
        files += len(names)
        if files > MAX_WALK_ENTRIES:
            return files, 0, f"stopped counting after {MAX_WALK_ENTRIES} files"
    unreadable = len(problems)
    warning = f"{unreadable} subdirectory(ies) could not be listed" if problems else ""
    return files, unreadable, warning
