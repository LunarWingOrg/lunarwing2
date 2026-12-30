"""Copy a Hermes agent's non-code workspace files into a new tenant.

Everything this adapter imports so far is a *row*: markdown becomes
``memory_documents``, the board becomes ``agent_jobs``. An agent also keeps
plain files on disk that no row represents — data files, mounted volumes,
tool configuration, generated artifacts. Those live under ``<home>/workspace``
(and any directory the operator names with ``--copy-dir``), and without this
step a migrated agent loses them silently.

What is copied, and what is refused:

* the source home is **untrusted input** and the copy runs as root, so a
  symlink is never followed (a link is copied as a link, never as its target),
  a special file (device, socket, fifo) is skipped with a warning, and no path
  may escape the source root;
* names the importer already owns are skipped rather than clobbered:
  ``SOUL.md`` and ``memories/`` are imported as documents, ``skills/`` is
  installed by the skills path, and the SQLite stores (``state.db``,
  ``kanban.db``, ``memory_store.db``, ``mem0_qdrant/``) are imported as rows —
  copying them would give the tenant a second, unreferenced database;
* secrets are **not** copied: ``.env`` and ``auth.json`` are encrypted into the
  ``secrets`` table instead, so a plaintext credential never lands in the state
  dir;
* the destination is written under ``<LUNARWING_BASE_DIR>/workspace/`` — the
  directory the daemon exposes to tools (``lunarwing_workspace_dir``), not the
  base dir itself, which also holds key material.

The copy is idempotent: a file is replaced only when its content differs, so a
re-import does not rewrite an unchanged tree, and it never deletes a file the
tenant created itself.
"""

from __future__ import annotations

import hashlib
import os
import shutil
import stat
from dataclasses import dataclass, field
from pathlib import Path

# Names the row importers already own. Copying them would duplicate state the
# tenant can already reach, or plant a database nothing reads.
ROW_OWNED = frozenset(
    {
        "SOUL.md",
        "memories",
        "skills",
        "state.db",
        "state.db-shm",
        "state.db-wal",
        "kanban.db",
        "kanban.db-shm",
        "kanban.db-wal",
        "memory_store.db",
        "memory_store.db-shm",
        "memory_store.db-wal",
        "mem0_qdrant",
        "mem0.json",
        ".env",
        "auth.json",
    }
)

# Skip SQLite sidecars and lock files for any store, not just the named ones.
_SKIP_SUFFIXES = ("-shm", "-wal", "-journal", ".lock")

# Guard rails: a workspace is data, not a reason to fill the tenant's disk.
MAX_FILES = 200_000
MAX_TOTAL_BYTES = 8 * 1024**3
MAX_FILE_BYTES = 256 * 1024**2


class WorkspaceCopyError(Exception):
    """Raised when a copy cannot start (bad root, bad destination)."""


@dataclass
class CopyReport:
    """What one source root contributed."""

    source: str
    destination: str
    files_copied: int = 0
    files_unchanged: int = 0
    bytes_copied: int = 0
    skipped: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)

    @property
    def touched(self) -> int:
        return self.files_copied + self.files_unchanged


def source_roots(home: Path, extra: list[str] | None = None) -> list[Path]:
    """Directories to copy: ``<home>/workspace`` plus any ``--copy-dir``."""
    roots: list[Path] = []
    default = home / "workspace"
    if default.is_dir() and not default.is_symlink():
        roots.append(default)
    for raw in extra or []:
        candidate = Path(raw).expanduser()
        if not candidate.is_absolute():
            candidate = home / candidate
        resolved = candidate.resolve()
        if not resolved.is_dir():
            raise WorkspaceCopyError(f"--copy-dir {raw!r} is not a directory")
        if resolved not in [root.resolve() for root in roots]:
            roots.append(resolved)
    return roots


def destination_root(env: dict[str, str], plan_tenant: str) -> Path:
    """``<LUNARWING_BASE_DIR>/workspace``, the directory tools may read."""
    base = (env.get("LUNARWING_BASE_DIR") or "").strip()
    if not base:
        base = f"/home/{plan_tenant}/lunarwing/state"
    return Path(base) / "workspace"


def copy_roots(
    roots: list[Path],
    destination: Path,
    *,
    owner: str | None = None,
) -> list[CopyReport]:
    """Copy every root into *destination*, one report per root."""
    if not roots:
        return []
    _reject_symlinked_ancestors(destination)
    reports = []
    for root in roots:
        reports.append(_copy_root(root, destination, owner))
    return reports


def _copy_root(root: Path, destination: Path, owner: str | None) -> CopyReport:
    report = CopyReport(source=str(root), destination=str(destination))
    budget = {"files": 0, "bytes": 0}
    try:
        destination.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        raise WorkspaceCopyError(f"cannot create {destination}: {exc}") from exc

    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        current = Path(dirpath)
        rel_dir = current.relative_to(root)
        _prune_dirnames(current, dirnames, rel_dir, report)
        for name in sorted(filenames):
            _copy_file(current / name, root, destination, budget, report)

    _normalize_modes(destination, owner, report)
    return report


def _prune_dirnames(
    current: Path, dirnames: list[str], rel_dir: Path, report: CopyReport
) -> None:
    """Drop row-owned and symlinked directories before os.walk descends."""
    keep: list[str] = []
    for name in sorted(dirnames):
        rel = (rel_dir / name).as_posix()
        if name in ROW_OWNED or rel in ROW_OWNED:
            report.skipped.append(f"{rel}/ (imported as rows)")
            continue
        if (current / name).is_symlink():
            report.skipped.append(f"{rel}/ (symlinked directory)")
            continue
        keep.append(name)
    dirnames[:] = keep


def _copy_file(
    source: Path,
    root: Path,
    destination: Path,
    budget: dict[str, int],
    report: CopyReport,
) -> None:
    rel = source.relative_to(root).as_posix()
    name = source.name
    if name in ROW_OWNED or rel in ROW_OWNED:
        report.skipped.append(f"{rel} (imported as rows or secrets)")
        return
    if name.endswith(_SKIP_SUFFIXES):
        report.skipped.append(f"{rel} (SQLite sidecar / lock)")
        return

    try:
        info = source.lstat()
    except OSError as exc:
        report.warnings.append(f"{rel}: cannot stat: {exc}")
        return

    if stat.S_ISLNK(info.st_mode):
        # A link is copied as a link: following it would let an untrusted home
        # hand the tenant a copy of anything on the host.
        _copy_symlink(source, destination / rel, rel, report)
        return
    if not stat.S_ISREG(info.st_mode):
        report.skipped.append(f"{rel} (not a regular file)")
        return
    if info.st_size > MAX_FILE_BYTES:
        report.skipped.append(f"{rel} ({info.st_size} bytes > {MAX_FILE_BYTES})")
        return
    if budget["files"] >= MAX_FILES or budget["bytes"] + info.st_size > MAX_TOTAL_BYTES:
        report.skipped.append(f"{rel} (copy budget exhausted)")
        return

    target = destination / rel
    if _same_content(source, target):
        report.files_unchanged += 1
        return
    try:
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, target, follow_symlinks=False)
    except OSError as exc:
        report.warnings.append(f"{rel}: copy failed: {exc}")
        return
    budget["files"] += 1
    budget["bytes"] += info.st_size
    report.files_copied += 1
    report.bytes_copied += info.st_size


def _copy_symlink(source: Path, target: Path, rel: str, report: CopyReport) -> None:
    try:
        link = os.readlink(source)
        if target.is_symlink() and os.readlink(target) == link:
            report.files_unchanged += 1
            return
        target.parent.mkdir(parents=True, exist_ok=True)
        if target.is_symlink() or target.exists():
            target.unlink()
        os.symlink(link, target)
    except OSError as exc:
        report.warnings.append(f"{rel}: symlink not copied: {exc}")
        return
    report.files_copied += 1


def _same_content(source: Path, target: Path) -> bool:
    """Cheap equality: same size, then a streaming digest comparison."""
    try:
        if not target.is_file() or target.is_symlink():
            return False
        if target.stat().st_size != source.stat().st_size:
            return False
    except OSError:
        return False
    return _digest(source) == _digest(target)


def _digest(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def _reject_symlinked_ancestors(path: Path) -> None:
    """Refuse to create anything under a symlinked ancestor.

    ``mkdir(parents=True)`` follows symlinks, so a tenant tree that already
    contains one would let this import write outside the workspace.
    """
    for ancestor in reversed(path.parents):
        if ancestor.is_symlink():
            raise WorkspaceCopyError(
                f"{ancestor} is a symlink — refusing to create {path} through it"
            )


def _normalize_modes(root: Path, owner: str | None, report: CopyReport) -> None:
    """Make the tree readable by the tenant daemon, not just by root."""
    uid, gid = _owner_ids(owner)
    for path in [root, *root.rglob("*")]:
        try:
            if path.is_symlink():
                continue
            os.chmod(path, 0o755 if path.is_dir() else 0o644)
            if uid is not None and gid is not None:
                os.chown(path, uid, gid)
        except OSError as exc:
            report.warnings.append(f"{path}: could not hand over: {exc}")


def _owner_ids(owner: str | None) -> tuple[int | None, int | None]:
    if not owner:
        return None, None
    try:
        import pwd

        entry = pwd.getpwnam(owner)
    except (ImportError, KeyError):
        return None, None
    return entry.pw_uid, entry.pw_gid
