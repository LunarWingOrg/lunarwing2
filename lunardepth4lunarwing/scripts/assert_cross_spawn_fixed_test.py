#!/usr/bin/env python3
"""Tests for the cross-spawn release floor assertion."""

import json
import tempfile
import unittest
from pathlib import Path

import assert_cross_spawn_fixed as MODULE


class IsFixedTest(unittest.TestCase):
    def test_fixed_releases(self):
        for version in ("7.1.1", "7.1.2", "7.2.0", "8.0.0", "6.0.8", "6.0.10"):
            self.assertTrue(MODULE.is_fixed(version), version)

    def test_vulnerable_releases(self):
        for version in ("7.0.6", "7.1.0", "6.0.7", "5.1.0", "4.0.2"):
            self.assertFalse(MODULE.is_fixed(version), version)

    def test_unparsable_fails_closed(self):
        for version in ("", "7.1", "7.1.1-beta.1", "v7.1.1", "latest", "7.1.1.1"):
            self.assertFalse(MODULE.is_fixed(version), version)


class OffendersTest(unittest.TestCase):
    def tree(self, version: str) -> Path:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        package = Path(temporary.name) / "node_modules" / "cross-spawn"
        package.mkdir(parents=True)
        (package / "package.json").write_text(json.dumps({"name": "cross-spawn", "version": version}))
        return Path(temporary.name)

    def test_fixed_copy_passes(self):
        self.assertEqual(MODULE.offenders(self.tree("7.1.2")), [])

    def test_vulnerable_copy_is_reported(self):
        found = MODULE.offenders(self.tree("7.0.6"))
        self.assertEqual(len(found), 1)
        self.assertIn("7.0.6", found[0])

    def test_unversioned_manifest_is_reported(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        package = Path(temporary.name) / "cross-spawn"
        package.mkdir()
        (package / "package.json").write_text(json.dumps({"name": "cross-spawn"}))
        self.assertEqual(len(MODULE.offenders(Path(temporary.name))), 1)

    def test_malformed_manifest_is_reported(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        package = Path(temporary.name) / "cross-spawn"
        package.mkdir()
        (package / "package.json").write_text("{not json")
        self.assertEqual(len(MODULE.offenders(Path(temporary.name))), 1)

    def test_missing_manifest_is_not_reported(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        (Path(temporary.name) / "node_modules").mkdir()
        self.assertEqual(MODULE.offenders(Path(temporary.name)), [])


if __name__ == "__main__":
    unittest.main()
