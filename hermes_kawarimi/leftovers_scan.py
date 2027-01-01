"""Inventory the parts of a Hermes migration that need manual review (WI#1324).

This read-only scan counts schedules, MCP servers, media, hooks and plugin
data independently of any workspace copy plan. Unreadable sources are
reported separately. Hermes can derive schedule names from prompts, so the
inventory identifies jobs only by their positions in the source file.

The renderer (:mod:`hermes_kawarimi.leftovers`) turns the inventory into report
lines so ``inspect``, a dry-run ``import`` and the wizard all say the same
thing.
"""

from __future__ import annotations

import json
import os
import stat
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

# Count files independently of workspace copies. Several messages can refer
# to one file and a cached file may have no references at all.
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

    ``entries`` holds the first few labels (job numbers, server names, hook
    and plugin entries). ``items`` counts all readable items. ``unreadable``
    distinguishes an incomplete scan from an empty store.

    ``follow_up`` applies to each item. Omit it when the follow-up concerns
    a different unit, such as message references rather than media files.
    """

    key: str
    label: str
    reason: str
    carried: str = "handled"
    follow_up: str | None = "need review"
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
        if self.unreadable and not self.items:
            return f"{self.label}: count unknown"
        return f"{self.items} {self.label}"

    @property
    def count_line(self) -> str:
        """``"6 cron schedules found · 0 activated · 6 need review"``."""
        if self.unreadable and not self.items:
            return self.headcount
        line = f"{self.headcount} found · 0 {self.carried}"
        if self.follow_up:
            line += f" · {self.items} {self.follow_up}"
        return line


@dataclass
class LeftoverInventory:
    """Everything one Hermes home holds that the import leaves behind."""

    schedules: Leftover = field(
        default_factory=lambda: Leftover(
            key="schedules",
            label="cron schedules",
            reason="no LunarWing routine is created; re-create each job in the tenant",
            carried="activated",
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
            reason="--copy-dir can copy files; message references stay unchanged",
            carried="references relinked",
            follow_up=None,
        )
    )
    hooks: Leftover = field(
        default_factory=lambda: Leftover(
            key="hooks",
            label="hooks",
            reason="inventoried only; no imported script is executed",
            carried="executed",
        )
    )
    plugin_data: Leftover = field(
        default_factory=lambda: Leftover(
            key="plugin_data",
            label="plugin data entries",
            reason="per-plugin stores are not read",
            carried="read",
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


def read_leftovers(
    home: Path, config: dict[str, Any] | None = None, *, config_readable: bool = True
) -> LeftoverInventory:
    """Inventory *home*'s unmapped data. Read-only; never raises on bad input.

    *config* is the already-parsed ``config.yaml`` mapping. A failed parse
    leaves that mapping empty, so track MCP coverage separately.
    """
    inventory = LeftoverInventory()
    if not home.is_dir():
        return inventory
    _read_schedules(home, inventory.schedules)
    if config_readable:
        _read_mcp_servers(config or {}, inventory.mcp_servers)
    else:
        inventory.mcp_servers.unreadable += 1
    _count_media(home, inventory.media)
    _count_behaviour(home, BEHAVIOUR_DIRS[0], inventory.hooks)
    _count_behaviour(home, BEHAVIOUR_DIRS[1], inventory.plugin_data)
    return inventory


def _read_schedules(home: Path, out: Leftover) -> None:
    """Read ``cron/jobs.json`` with the same optional UTF-8 BOM as Hermes."""
    path = home / "cron" / "jobs.json"
    try:
        # is_file() can hide a permission error traversing cron/.
        if not stat.S_ISREG(path.stat().st_mode):
            return
        raw = path.read_text(encoding="utf-8-sig")
    except FileNotFoundError:
        return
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
    """Number jobs by position, including in diagnostics for malformed entries."""
    while isinstance(data, dict) and isinstance(data.get("jobs"), (list, dict)):
        data = data["jobs"]
    if not isinstance(data, (list, dict)):
        out.unreadable += 1
        out.warnings.append("cron/jobs.json holds neither a list nor an object")
        return
    # Even a name next to a valid ID can be the first 50 prompt characters.
    entries = data.values() if isinstance(data, dict) else data
    for position, entry in enumerate(entries, start=1):
        if isinstance(entry, dict):
            out.add_entry(f"job {position}")
        else:
            out.unreadable += 1
            out.warnings.append(f"cron/jobs.json entry {position} is not an object")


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
