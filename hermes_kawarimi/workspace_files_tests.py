"""Tests for the workspace file copy.

The source home is untrusted input and ``--apply`` runs as root, so the
properties that matter are: a symlink is never followed, a destination reached
through a symlinked ancestor is refused, row-owned names and plaintext
credentials are skipped, and a re-import never overwrites tenant files.
"""

from __future__ import annotations

import os
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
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

    def test_saved_relative_dir_never_expands_to_the_applying_users_home(self) -> None:
        home = _Home()
        self.addCleanup(home.cleanup)
        (home.root / "~").mkdir()
        self.assertEqual(wf.source_roots(home.root, ["~"]), [home.workspace, home.root / "~"])

    def test_refuses_linked_and_escaping_extra_roots(self) -> None:
        home = _Home()
        self.addCleanup(home.cleanup)
        (home.root / "alias").symlink_to(home.workspace)
        for name in ("alias", "../home"):
            with self.subTest(name=name), self.assertRaises(wf.WorkspaceCopyError):
                wf.source_roots(home.root, [name])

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

    def test_a_symlink_is_neither_copied_nor_followed(self) -> None:
        secret = self.home.root / "host-secret.txt"
        secret.write_text("do not copy me")
        self.addCleanup(lambda: secret.unlink(missing_ok=True))
        os.symlink(secret, self.home.workspace / "escape")

        report = self.home.copy()

        target = self.home.dest / "escape"
        self.assertFalse(target.is_symlink() or target.exists())
        self.assertTrue(any("symlink" in entry for entry in report.skipped))

    def test_a_symlinked_directory_is_not_descended(self) -> None:
        outside = self.home.root / "outside"
        outside.mkdir()
        (outside / "secret.txt").write_text("nope")
        os.symlink(outside, self.home.workspace / "linkdir")
        self.home.write("keep.txt")

        report = self.home.copy()

        self.assertFalse((self.home.dest / "linkdir").exists())
        self.assertTrue(any("symlink" in entry for entry in report.skipped))
        self.assertTrue((self.home.dest / "keep.txt").is_file())

    def test_a_symlinked_ancestor_destination_is_refused(self) -> None:
        base = self.home.root
        real = base / "real"
        real.mkdir()
        os.symlink(real, base / "link")
        self.home.write("keep.txt")

        with self.assertRaises(wf.WorkspaceCopyError):
            wf.copy_roots([self.home.workspace], base / "link" / "ws")

    def test_an_oversized_file_is_skipped(self) -> None:
        self.home.write("big.bin", "xx")  # 2 bytes, over the patched 1-byte cap
        with mock.patch.object(wf, "MAX_FILE_BYTES", 1):
            report = self.home.copy()
        self.assertEqual(report.files_copied, 0)
        self.assertTrue(any("bytes >" in entry for entry in report.skipped))

    def test_file_and_byte_budgets_span_all_roots(self) -> None:
        self.home.write("a.txt", "abc")
        extra = self.home.root / "extra"
        extra.mkdir()
        (extra / "b.txt").write_text("xyz")
        for key, cap in (("MAX_FILES", 1), ("MAX_TOTAL_BYTES", 3)):
            with self.subTest(key=key), mock.patch.object(wf, key, cap):
                dest = self.home.dest / key
                first, second = wf.copy_roots([self.home.workspace, extra], dest)
                self.assertEqual(first.files_copied, 1)
                self.assertEqual(second.files_copied, 0)
                self.assertIn("budget exhausted", second.skipped[0])
                self.assertFalse((dest / "b.txt").exists())

    def test_source_collisions_abort_before_creating_anything(self) -> None:
        self.home.write("a.txt")
        self.home.write("dir/game.txt")
        for name in ("dir/game.txt", "dir", "a.txt/child"):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                file = Path(tmp) / name
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text("other")
                with self.assertRaisesRegex(wf.WorkspaceCopyError, "collision"):
                    wf.copy_roots([self.home.workspace, Path(tmp)], self.home.dest)
                self.assertFalse(self.home.dest.exists())

    def test_destination_links_at_every_level_fail_before_any_write(self) -> None:
        self.home.write("a.txt")
        self.home.write("nested/data.txt")
        for rel in (".", "nested", "nested/data.txt"):
            with self.subTest(rel=rel), tempfile.TemporaryDirectory() as tmp:
                dest = Path(tmp) / "workspace"
                link = dest / rel
                link.parent.mkdir(parents=True, exist_ok=True)
                outside = Path(tmp) / "outside"
                outside.mkdir()
                link.symlink_to(outside)
                with self.assertRaises(wf.WorkspaceCopyError):
                    wf.copy_roots([self.home.workspace], dest)
                self.assertEqual(list(outside.iterdir()), [])
                self.assertFalse((dest / "a.txt").exists())

    def test_reimport_keeps_identical_files_and_refuses_different_bodies(self) -> None:
        path = self.home.write("a.txt", "one")
        self.home.write("b.txt", "two")

        first = self.home.copy()
        second = self.home.copy()
        self.assertEqual((first.files_copied, first.files_unchanged), (2, 0))
        self.assertEqual((second.files_copied, second.files_unchanged), (0, 2))

        path.write_text("one changed", encoding="utf-8")
        with self.assertRaisesRegex(wf.WorkspaceCopyError, "collision"):
            self.home.copy()
        self.assertEqual((self.home.dest / "a.txt").read_text(), "one")

    def test_a_file_the_tenant_created_is_never_deleted(self) -> None:
        self.home.write("a.txt")
        self.home.copy()
        (self.home.dest / "tenant-own.txt").write_text("mine")

        self.home.copy()

        self.assertTrue((self.home.dest / "tenant-own.txt").is_file())

    def test_unrelated_modes_and_ownership_are_untouched(self) -> None:
        self.home.dest.mkdir(parents=True)
        for name, mode in (("secret", 0o600), ("script", 0o700)):
            path = self.home.dest / name
            path.write_text("private")
            path.chmod(mode)
        before = {p: p.stat() for p in self.home.dest.iterdir()}
        self.home.write("data/new")
        self.home.copy()
        for path, old in before.items():
            now = path.stat()
            self.assertEqual((old.st_mode, old.st_uid, old.st_gid, old.st_ctime_ns),
                             (now.st_mode, now.st_uid, now.st_gid, now.st_ctime_ns))

    def test_bad_account_or_other_tenant_destination_is_refused(self) -> None:
        self.home.write("file")
        for owner in ("root", "no-such-lunarwing-account"):
            with self.assertRaises(wf.WorkspaceCopyError):
                wf.copy_roots([self.home.workspace], self.home.dest, owner=owner)
        self.assertFalse(self.home.dest.exists())

    def test_new_files_are_private(self) -> None:
        self.home.write("a.txt")
        os.chmod(self.home.workspace / "a.txt", 0o600)
        self.home.copy()
        mode = (self.home.dest / "a.txt").stat().st_mode & 0o777
        self.assertEqual(mode, 0o600)

    def test_late_collision_cannot_overwrite_new_tenant_file(self) -> None:
        self.home.write("data.txt")
        self.home.dest.mkdir(parents=True)
        target = self.home.dest / "data.txt"
        transfer = wf._transfer

        def race(source, size, write):
            transfer(source, size, write)
            target.write_text("mine")

        with mock.patch.object(wf, "_transfer", side_effect=race), self.assertRaises(wf.WorkspaceCopyError):
            self.home.copy()
        self.assertEqual(target.read_text(), "mine")
        self.assertEqual(list(self.home.dest.iterdir()), [target])

    def test_late_failure_reports_partial_copy_and_discards_staging_file(self) -> None:
        self.home.write("a")
        self.home.write("b")
        transfer = wf._transfer

        def fail_second(source, size, write):
            transfer(source, size, write)
            if (self.home.dest / "a").exists():
                raise OSError("disk full")

        with (
            mock.patch.object(wf, "_transfer", side_effect=fail_second),
            self.assertRaisesRegex(wf.WorkspaceCopyError, "stopped at b after copying 1"),
        ):
            self.home.copy()
        self.assertEqual(list(self.home.dest.iterdir()), [self.home.dest / "a"])

    def test_credential_scope_restored_even_if_copy_fails(self) -> None:
        account = SimpleNamespace(pw_uid=1100, pw_gid=1101)
        calls = []
        with (
            mock.patch.object(os, "geteuid", return_value=0),
            mock.patch.object(os, "getegid", return_value=0),
            mock.patch.object(os, "getgroups", return_value=[0, 4]),
            mock.patch.object(os, "setgroups", side_effect=lambda groups: calls.append(groups)),
            mock.patch.object(os, "setegid", side_effect=lambda gid: calls.append(("gid", gid))),
            mock.patch.object(os, "seteuid", side_effect=lambda uid: calls.append(("uid", uid))),
            mock.patch.object(wf.threading, "active_count", return_value=1),
            self.assertRaises(OSError),
            wf._tenant_access(account),
        ):
            raise OSError("copy failed")
        self.assertEqual(calls, [[], ("gid", 1101), ("uid", 1100), ("uid", 0), ("gid", 0), [0, 4]])

    def test_managed_copy_requires_the_accounts_own_workspace(self) -> None:
        self.home.write("data.txt")
        account = SimpleNamespace(pw_dir=str(self.home.root), pw_uid=1100, pw_gid=1101)
        with mock.patch("pwd.getpwnam", return_value=account), self.assertRaisesRegex(
            wf.WorkspaceCopyError, "outside tenant"
        ):
            wf.copy_roots([self.home.workspace], self.home.dest, owner="tenant")
        self.assertFalse(self.home.dest.exists())

    def test_no_roots_means_no_reports(self) -> None:
        self.assertEqual(wf.copy_roots([], self.home.dest), [])


if __name__ == "__main__":
    unittest.main()
