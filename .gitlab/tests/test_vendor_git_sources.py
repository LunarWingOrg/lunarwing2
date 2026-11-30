#!/usr/bin/env python3
"""Regression coverage for WI#946 vendored git-source resolution."""

import importlib.util
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "ic/scripts/check-vendor-git-sources.py"
spec = importlib.util.spec_from_file_location("check_vendor_git_sources", SCRIPT)
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

GIT_URL = "https://github.com/astral-sh/ruff.git"
REV = "6ded4bed1651e30b34dd04cdaa50c763036abb0d"
SOURCE_ID = f"git+{GIT_URL}?rev={REV}"


class VendorGitSourceTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.config = self.root / "config.toml"
        self.lock = self.root / "Cargo.lock"
        self.write_config()
        self.write_lock()

    def write_config(self, source_id=SOURCE_ID, rev=REV, replacement="vendored-sources"):
        self.config.write_text(
            f'[source."{source_id}"]\n'
            f'git = "{GIT_URL}"\n'
            f'rev = "{rev}"\n'
            f'replace-with = "{replacement}"\n',
            encoding="utf-8",
        )

    def write_lock(self, source_id=SOURCE_ID):
        self.lock.write_text(
            'version = 4\n\n'
            '[[package]]\n'
            'name = "ruff_python_ast"\n'
            'version = "0.0.0"\n'
            f'source = "{source_id}#locked-commit"\n',
            encoding="utf-8",
        )

    def errors(self):
        locked = guard.locked_git_sources([self.lock])
        return guard.audit_git_sources(self.config, locked)

    @unittest.skipUnless(shutil.which("git"), "git not installed in this image")
    def test_real_tree_passes(self):
        locked = guard.locked_git_sources(guard.tracked_lockfiles())
        self.assertEqual(guard.audit_git_sources(guard.CONFIG, locked), [])
        self.assertEqual(len(locked), 1)
        self.assertEqual(
            {path.relative_to(ROOT) for paths in locked.values() for path in paths},
            {Path("ic/Cargo.lock"), Path("ic/bridges/xmpp-bridge/Cargo.lock")},
        )

    def test_locked_fragment_does_not_change_source_identity(self):
        self.assertEqual(self.errors(), [])

    def test_missing_replacement_fails(self):
        self.config.write_text("", encoding="utf-8")
        self.assertTrue(any("missing vendored replacement" in error for error in self.errors()))

    def test_changed_revision_fails_as_missing_and_stale(self):
        changed_rev = "0" * 40
        changed_source = f"git+{GIT_URL}?rev={changed_rev}"
        self.write_lock(changed_source)
        errors = self.errors()
        self.assertTrue(any(changed_source in error and "missing" in error for error in errors))
        self.assertTrue(any(SOURCE_ID in error and "stale" in error for error in errors))

    def test_original_source_definition_is_required(self):
        self.config.write_text(
            f'[source."{SOURCE_ID}"]\nreplace-with = "vendored-sources"\n',
            encoding="utf-8",
        )
        errors = self.errors()
        self.assertTrue(any("must define git" in error for error in errors))
        self.assertTrue(any("must define rev" in error for error in errors))

    def test_replacement_must_use_the_shared_vendor_directory(self):
        self.write_config(replacement="another-directory")
        self.assertTrue(any("replace-with" in error for error in self.errors()))

    @mock.patch.object(guard.subprocess, "run")
    def test_offline_metadata_uses_a_new_empty_home_for_each_root(self, run):
        homes = []

        def record(command, **kwargs):
            home = kwargs["env"]["CARGO_HOME"]
            self.assertEqual(list(Path(home).iterdir()), [])
            homes.append(home)
            self.assertIn("--offline", command)
            self.assertIn("--locked", command)
            return subprocess.CompletedProcess(command, 0)

        run.side_effect = record
        lockfiles = [ROOT / "ic/Cargo.lock", ROOT / "ic/bridges/xmpp-bridge/Cargo.lock"]
        self.assertEqual(guard.run_offline_metadata(lockfiles), 0)
        self.assertEqual(run.call_count, 2)
        self.assertEqual(len(set(homes)), 2)


if __name__ == "__main__":
    unittest.main()
