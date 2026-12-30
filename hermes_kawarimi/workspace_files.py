"""Plan a single, bounded overlay of plain files into a tenant workspace.

Both trees may change after preview. Open every component relative to a
directory descriptor without following links. Never truncate, chmod or chown
an existing file: the importer has no durable record of who created it.
"""

from __future__ import annotations

import hashlib
import os
import secrets
import stat
import threading
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path

ROW_OWNED = frozenset({
    "SOUL.md", "memories", "skills", "state.db", "kanban.db", "memory_store.db",
    "mem0_qdrant", "mem0.json", ".env", "auth.json",
})
_SKIP_SUFFIXES = ("-shm", "-wal", "-journal", ".lock")
MAX_FILES = 200_000
MAX_TOTAL_BYTES = 8 * 1024**3
MAX_FILE_BYTES = 256 * 1024**2
_DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW


class WorkspaceCopyError(Exception):
    """A selected root or destination cannot be copied safely."""


@dataclass
class CopyReport:
    source: str
    destination: str
    files_planned: int = 0
    files_copied: int = 0
    files_unchanged: int = 0
    bytes_copied: int = 0
    skipped: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)


@dataclass
class CopyPlan:
    reports: list[CopyReport] = field(default_factory=list)
    # Paths relative to the common destination, across *all* selected roots.
    files: dict[Path, tuple[CopyReport, int]] = field(default_factory=dict)
    directories: set[Path] = field(default_factory=set)
    total_bytes: int = 0

    def add(self, rel: Path, size: int, report: CopyReport) -> None:
        if size > MAX_FILE_BYTES:
            report.skipped.append(f"{rel} ({size} bytes > {MAX_FILE_BYTES})")
        elif len(self.files) >= MAX_FILES or self.total_bytes + size > MAX_TOTAL_BYTES:
            report.skipped.append(f"{rel} (copy budget exhausted)")
        elif rel in self.files or rel in self.directories or any(
            parent in self.files for parent in rel.parents
        ):
            raise WorkspaceCopyError(f"workspace path collision across source roots: {rel}")
        else:
            self.files[rel] = report, size
            report.files_planned += 1
            self.directories.update(rel.parents)
            self.total_bytes += size


@contextmanager
def _directory(path: Path, *, create: bool = False):
    """Pin each component, including the root of the workspace itself."""
    path = path.absolute()
    if ".." in path.parts:
        raise WorkspaceCopyError(f"parent traversal refused: {path}")
    fd = os.open("/", _DIR_FLAGS)
    try:
        for part in path.parts[1:]:
            try:
                child = os.open(part, _DIR_FLAGS, dir_fd=fd)
            except FileNotFoundError:
                if not create:
                    raise
                os.mkdir(part, 0o700, dir_fd=fd)
                child = os.open(part, _DIR_FLAGS, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd
    finally:
        os.close(fd)


def source_roots(home: Path, extra: list[str] | None = None) -> list[Path]:
    """Relative --copy-dir values stay under home; absolute ones are explicit."""
    roots = []
    for index, raw in enumerate(["workspace", *(extra or [])]):
        # A relative path in a saved plan must not expand against root's home
        # when a non-privileged preview is later applied with sudo.
        root = (home / raw).absolute()
        if root in roots:
            continue
        try:
            with _directory(root):
                roots.append(root)
        except FileNotFoundError as exc:
            if index:
                raise WorkspaceCopyError(f"--copy-dir {raw!r} is not a directory") from exc
        except OSError as exc:
            raise WorkspaceCopyError(f"unsafe or unreadable workspace root {root}: {exc}") from exc
    return roots


def destination_root(env: dict[str, str], plan_tenant: str) -> Path:
    base = (env.get("LUNARWING_BASE_DIR") or "").strip()
    return Path(base or f"/home/{plan_tenant}/lunarwing/state") / "workspace"


def _walk_error(exc: OSError) -> None:
    raise WorkspaceCopyError(f"cannot scan workspace: {exc}") from exc


def _scan_directory(
    plan: CopyPlan, report: CopyReport, folder: str, dirs: list[str], files: list[str], fd: int
) -> None:
    eligible_dirs = []
    for name in [*sorted(dirs), *sorted(files)]:
        rel = Path(folder) / name
        info = os.stat(name, dir_fd=fd, follow_symlinks=False)
        if name in ROW_OWNED:
            report.skipped.append(f"{rel} (imported as rows or secrets)")
        elif stat.S_ISLNK(info.st_mode):
            report.skipped.append(f"{rel} (symlink)")
        elif stat.S_ISDIR(info.st_mode):
            eligible_dirs.append(name)
        elif name.endswith(_SKIP_SUFFIXES):
            report.skipped.append(f"{rel} (SQLite sidecar / lock)")
        elif not stat.S_ISREG(info.st_mode):
            report.skipped.append(f"{rel} (not a regular file)")
        else:
            plan.add(rel, info.st_size, report)
    dirs[:] = eligible_dirs


def plan_copy(roots: list[Path], destination: Path | None = None) -> CopyPlan:
    """Preview and apply use the same exclusions, collision checks and budget."""
    plan = CopyPlan()
    for root in roots:
        report = CopyReport(str(root), str(destination or "<base>/workspace"))
        plan.reports.append(report)
        try:
            with _directory(root) as root_fd:
                for folder, dirs, files, fd in os.fwalk(".", dir_fd=root_fd, onerror=_walk_error):
                    _scan_directory(plan, report, folder, dirs, files, fd)
        except OSError as exc:
            raise WorkspaceCopyError(f"cannot scan {root}: {exc}") from exc
    return plan


@contextmanager
def _regular_file(path: Path, size: int):
    with _directory(path.parent) as parent:
        fd = os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
    with os.fdopen(fd, "rb") as handle:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size != size:
            raise WorkspaceCopyError(f"unexpected workspace file type or size: {path}")
        yield handle


def _transfer(source, size: int, write) -> None:
    """Never read or write past the reserved byte count if the file grows."""
    while size:
        block = source.read(min(size, 1024 * 1024))
        if not block:
            raise WorkspaceCopyError("workspace file shrank during copy")
        write(block)
        size -= len(block)
    if source.read(1):
        raise WorkspaceCopyError("workspace file grew during copy")


def _digest(path: Path, size: int) -> bytes:
    digest = hashlib.sha256()
    with _regular_file(path, size) as handle:
        _transfer(handle, size, digest.update)
    return digest.digest()


@contextmanager
def _tenant_access(account):
    """Only source reads require root. Create files as the tenant, never chown a path."""
    if account is None or os.geteuid() == account.pw_uid:
        yield
        return
    # Effective IDs are process-wide. Only the single-threaded import CLI
    # may switch them, and supplementary groups must not convey root access.
    if os.geteuid() != 0 or threading.active_count() != 1:
        raise WorkspaceCopyError("cannot switch to tenant credentials safely")
    groups, gid = os.getgroups(), os.getegid()
    try:
        os.setgroups([])
        os.setegid(account.pw_gid)
        os.seteuid(account.pw_uid)
        yield
    finally:
        os.seteuid(0)
        os.setegid(gid)
        os.setgroups(groups)


def _preflight(plan: CopyPlan, destination: Path, account) -> list[Path]:
    """Check all existing targets, including directory/file conflicts, before writing."""
    pending = []
    for rel, (report, size) in plan.files.items():
        target = destination / rel
        try:
            with _tenant_access(account):
                with _directory(target.parent) as parent:
                    info = os.stat(target.name, dir_fd=parent, follow_symlinks=False)
                if not stat.S_ISREG(info.st_mode) or info.st_size != size:
                    raise WorkspaceCopyError(f"workspace destination collision: {target}")
                existing = _digest(target, size)
        except FileNotFoundError:
            pending.append(rel)
            continue
        if existing != _digest(Path(report.source) / rel, size):
            raise WorkspaceCopyError(f"workspace destination collision: {target}")
        report.files_unchanged += 1
    return pending


def _write_new(target: Path, source, size: int) -> None:
    with _directory(target.parent, create=True) as parent:
        # Publish the completed file only if the target still doesn't exist.
        # Unlike rename, link cannot replace a file added after preflight.
        staging = f".kawarimi-{secrets.token_hex(16)}"
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
        fd = os.open(staging, flags, 0o600, dir_fd=parent)
        try:
            with os.fdopen(fd, "wb") as handle:
                _transfer(source, size, handle.write)
            os.link(staging, target.name, src_dir_fd=parent, dst_dir_fd=parent, follow_symlinks=False)
        finally:
            os.unlink(staging, dir_fd=parent)


def copy_roots(
    roots: list[Path], destination: Path, *, owner: str | None = None
) -> list[CopyReport]:
    if not roots:
        return []
    try:
        account = None
        if owner:
            import pwd

            account = pwd.getpwnam(owner)
            expected = Path(account.pw_dir) / "lunarwing/state/workspace"
            if not account.pw_uid or destination != expected:
                raise WorkspaceCopyError(f"refusing workspace outside tenant {owner}'s state")
            # The provisioner owns the state directory; never create a tenant home.
            with _directory(destination.parent) as state:
                if os.fstat(state).st_uid != account.pw_uid:
                    raise WorkspaceCopyError(f"state directory not owned by tenant {owner}")
        plan = plan_copy(roots, destination)
        for copied, rel in enumerate(_preflight(plan, destination, account)):
            report, size = plan.files[rel]
            try:
                with _regular_file(Path(report.source) / rel, size) as source, _tenant_access(account):
                    _write_new(destination / rel, source, size)
            except (WorkspaceCopyError, OSError) as exc:
                raise WorkspaceCopyError(
                    f"stopped at {rel} after copying {copied} file(s): {exc}"
                ) from exc
            report.files_copied += 1
            report.bytes_copied += size
        return plan.reports
    except (KeyError, OSError) as exc:
        raise WorkspaceCopyError(f"workspace copy refused: {exc}") from exc
