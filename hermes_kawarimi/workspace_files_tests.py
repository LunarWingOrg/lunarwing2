"""Tests for the workspace file copy.

The source home is untrusted input and ``--apply`` runs as root, so the
properties that matter are: a symlink is never followed, a destination reached
through a symlinked ancestor is refused, row-owned names and plaintext
credentials are skipped rather than clobbered, and a re-import rewrites only
what changed.
"""

from __future__ import annotations

import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from hermes_kawarimi import workspace_files as wf


class _Home:
    """A synthetic Hermes home with a ``workspace`` tree."""

    def __init__(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name) / "home"
        self.workspace = self.root / "workspace"
        self.workspace.mkdir(parents=True)
        self.dest = Path(self._tmp.name) / "state" / "workspace"

    def write(self, rel: str, content: str = "data") -> Path:
        path = self.workspace / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return path

    def copy(self) -> wf.CopyReport:
        reports = wf.copy_roots(wf.source_roots(self.root), self.dest, owner=None)
        return reports[0]

    def cleanup(self) -> None:
        self._tmp.cleanup()


class SourceRootsTest(unittest.TestCase):
    def test_no_workspace_means_no_roots(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(wf.source_roots(Path(tmp)), [])

    def test_default_workspace_root_is_found(self) -> None:
        home = _Home()
        self.addCleanup(home.cleanup)
        roots = wf.source_roots(home.root)
        self.assertEqual([root.resolve() for root in roots], [home.workspace.resolve()])

    def test_extra_dirs_are_resolved_relative_to_the_home(self) -> None:
        home = _Home()
        self.addCleanup(home.cleanup)
        (home.root / "volumes").mkdir()
        roots = wf.source_roots(home.root, ["volumes"])
        self.assertEqual(len(roots), 2)
        self.assertEqual(roots[1].name, "volumes")

    def test_a_missing_extra_dir_is_an_error(self) -> None:
        home = _Home()
        self.addCleanup(home.cleanup)
        with self.assertRaises(wf.WorkspaceCopyError):
            wf.source_roots(home.root, ["nope"])

    def test_destination_follows_the_runtime_workspace_dir(self) -> None:
        self.assertEqual(
            wf.destination_root({"LUNARWING_BASE_DIR": "/srv/t/state"}, "t"),
            Path("/srv/t/state/workspace"),
        )
        self.assertEqual(
            wf.destination_root({}, "kageho"),
            Path("/home/kageho/lunarwing/state/workspace"),
        )


class CopyTest(unittest.TestCase):
    def setUp(self) -> None:
        self.home = _Home()
        self.addCleanup(self.home.cleanup)

    def test_ordinary_files_are_copied_with_their_tree(self) -> None:
        self.home.write("data/notes.csv", "a,b\n")
        self.home.write("config/tool.json", '{"x":1}')

        report = self.home.copy()

        self.assertEqual(report.files_copied, 2)
        self.assertEqual((self.home.dest / "data" / "notes.csv").read_text(), "a,b\n")
        self.assertEqual((self.home.dest / "config" / "tool.json").read_text(), '{"x":1}')

    def test_row_owned_names_are_skipped(self) -> None:
        self.home.write("SOUL.md", "persona")
        self.home.write("memories/MEMORY.md", "notes")
        self.home.write("skills/demo/SKILL.md", "skill")
        self.home.write("state.db", "sqlite")
        self.home.write("kanban.db", "sqlite")
        self.home.write("mem0_qdrant/collection/x", "points")
        self.home.write("keep.txt", "keep")

        report = self.home.copy()

        self.assertEqual(report.files_copied, 1)
        self.assertTrue((self.home.dest / "keep.txt").is_file())
        self.assertFalse((self.home.dest / "SOUL.md").exists())
        self.assertFalse((self.home.dest / "memories").exists())
        self.assertFalse((self.home.dest / "skills").exists())
        self.assertFalse((self.home.dest / "state.db").exists())
        self.assertTrue(any("SOUL.md" in entry for entry in report.skipped))

    def test_plaintext_credentials_are_never_copied(self) -> None:
        self.home.write(".env", "ANTHROPIC_API_KEY=sk-secret")
        self.home.write("auth.json", '{"token": "t"}')

        report = self.home.copy()

        self.assertEqual(report.files_copied, 0)
        self.assertFalse((self.home.dest / ".env").exists())
        self.assertFalse((self.home.dest / "auth.json").exists())
        for entry in report.skipped:
            self.assertNotIn("sk-secret", entry)

    def test_sqlite_sidecars_and_locks_are_skipped(self) -> None:
        self.home.write("custom.db-wal", "wal")
        self.home.write("custom.db-shm", "shm")
        self.home.write("custom.db-journal", "journal")
        self.home.write("custom.db.dispatch.lock", "")
        self.home.write("keep.txt")

        report = self.home.copy()

        self.assertEqual(report.files_copied, 1)
        self.assertEqual(len([e for e in report.skipped if "sidecar" in e]), 4)

    def test_a_symlink_is_copied_as_a_link_never_followed(self) -> None:
        secret = Path(tempfile.mkdtemp()) / "host-secret.txt"
        secret.write_text("do not copy me")
        self.addCleanup(lambda: secret.unlink(missing_ok=True))
        os.symlink(secret, self.home.workspace / "escape")

        self.home.copy()

        target = self.home.dest / "escape"
        self.assertTrue(target.is_symlink())
        self.assertEqual(os.readlink(target), str(secret))
        self.assertFalse(target.is_file() and not target.is_symlink())

    def test_a_symlinked_directory_is_not_descended(self) -> None:
        outside = Path(tempfile.mkdtemp())
        (outside / "secret.txt").write_text("nope")
        os.symlink(outside, self.home.workspace / "linkdir")
        self.home.write("keep.txt")

        report = self.home.copy()

        self.assertFalse((self.home.dest / "linkdir").exists())
        self.assertTrue(any("symlinked directory" in entry for entry in report.skipped))
        self.assertTrue((self.home.dest / "keep.txt").is_file())

    def test_a_symlinked_ancestor_destination_is_refused(self) -> None:
        base = Path(tempfile.mkdtemp())
        real = base / "real"
        real.mkdir()
        os.symlink(real, base / "link")
        self.home.write("keep.txt")

        with self.assertRaises(wf.WorkspaceCopyError):
            wf.copy_roots([self.home.workspace], base / "link" / "ws")

    def test_an_oversized_file_is_skipped(self) -> None:
        self.home.write("big.bin", "xx")  # 2 bytes, over the patched 1-byte cap
        report = wf.CopyReport(source="s", destination="d")
        budget = {"files": 0, "bytes": 0}
        with mock.patch.object(wf, "MAX_FILE_BYTES", 1):
            wf._copy_file(
                self.home.workspace / "big.bin",
                self.home.workspace,
                self.home.dest,
                budget,
                report,
            )
        self.assertEqual(report.files_copied, 0)
        self.assertTrue(any("bytes >" in entry for entry in report.skipped))

    def test_an_exhausted_budget_stops_copying(self) -> None:
        self.home.write("a.txt")
        self.home.write("b.txt")
        report = wf.CopyReport(source="s", destination="d")
        budget = {"files": wf.MAX_FILES, "bytes": 0}
        wf._copy_file(
            self.home.workspace / "a.txt",
            self.home.workspace,
            self.home.dest,
            budget,
            report,
        )
        self.assertEqual(report.files_copied, 0)
        self.assertTrue(any("budget exhausted" in entry for entry in report.skipped))

    def test_reimport_rewrites_only_what_changed(self) -> None:
        path = self.home.write("a.txt", "one")
        self.home.write("b.txt", "two")

        first = self.home.copy()
        second = self.home.copy()
        self.assertEqual((first.files_copied, first.files_unchanged), (2, 0))
        self.assertEqual((second.files_copied, second.files_unchanged), (0, 2))

        path.write_text("one changed", encoding="utf-8")
        third = self.home.copy()
        self.assertEqual((third.files_copied, third.files_unchanged), (1, 1))
        self.assertEqual((self.home.dest / "a.txt").read_text(), "one changed")

    def test_a_file_the_tenant_created_is_never_deleted(self) -> None:
        self.home.write("a.txt")
        self.home.copy()
        (self.home.dest / "tenant-own.txt").write_text("mine")

        self.home.copy()

        self.assertTrue((self.home.dest / "tenant-own.txt").is_file())

    def test_modes_are_widened_for_the_daemon(self) -> None:
        self.home.write("a.txt")
        os.chmod(self.home.workspace / "a.txt", 0o600)
        self.home.copy()
        mode = (self.home.dest / "a.txt").stat().st_mode & 0o777
        self.assertEqual(mode, 0o644)

    def test_no_roots_means_no_reports(self) -> None:
        self.assertEqual(wf.copy_roots([], self.home.dest), [])


if __name__ == "__main__":
    unittest.main()
