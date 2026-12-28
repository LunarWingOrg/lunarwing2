#!/usr/bin/env python3
"""Regression coverage for the .gitleaksignore drift guard (WI#1291)."""

import importlib.util
import pathlib
import shutil
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location(
    "check_gitleaksignore", ROOT / ".gitlab/scripts/check_gitleaksignore.py"
)
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


class FixtureTree:
    """A throwaway tree so pin checks run against known line counts."""

    def __init__(self, files: dict[str, str]):
        temporary = tempfile.TemporaryDirectory()
        self.directory = temporary
        self.root = pathlib.Path(temporary.name)
        self.tracked: set[str] = set()
        for name, content in files.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")
            self.tracked.add(name)

    def close(self):
        self.directory.cleanup()


class PinParsingTests(unittest.TestCase):
    def test_well_formed_pin_splits_into_its_three_fields(self):
        self.assertEqual(
            guard.parse_pin("ic/src/context/fallback.rs:generic-api-key:233"),
            ("ic/src/context/fallback.rs", "generic-api-key", 233),
        )

    def test_malformed_pins_are_refused(self):
        for pin in (
            "ic/src/lib.rs",
            "ic/src/lib.rs:generic-api-key",
            "ic/src/lib.rs:generic-api-key:",
            "ic/src/lib.rs:generic-api-key:abc",
            "ic/src/lib.rs::12",
        ):
            with self.subTest(pin=pin):
                with self.assertRaises(guard.PinError):
                    guard.parse_pin(pin)

    def test_glob_paths_are_refused(self):
        # .gitleaksignore pins are exact fingerprints; a glob is a path
        # allowlist and the project forbids those outright.
        for pin in (
            "ic/vendor/*/lib.rs:private-key:1",
            "ic/tests/test-pages/**:generic-api-key:3",
            "ic/src/[ab]*.rs:generic-api-key:9",
        ):
            with self.subTest(pin=pin):
                with self.assertRaises(guard.PinError):
                    guard.parse_pin(pin)


class ReadPinsTests(unittest.TestCase):
    def test_comments_and_blank_lines_are_not_pins(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / ".gitleaksignore"
            path.write_text(
                "# a comment\n"
                "\n"
                "a/b.rs:generic-api-key:1\n"
                "   \n"
                "  c/d.rs:private-key:2  \n",
                encoding="utf-8",
            )
            self.assertEqual(
                guard.read_pins(path),
                ["a/b.rs:generic-api-key:1", "c/d.rs:private-key:2"],
            )


class CheckPinTests(unittest.TestCase):
    def check(self, pin, files):
        tree = FixtureTree(files)
        self.addCleanup(tree.close)
        return guard.check_pin(pin, tree.tracked, tree.root)

    def test_untracked_path_is_refused(self):
        problems = self.check("no/such/file.rs:generic-api-key:1", {"kept.txt": "x\n"})
        self.assertEqual(len(problems), 1)
        self.assertIn("is not tracked in this tree", problems[0])

    def test_line_past_the_end_of_the_file_is_refused(self):
        problems = self.check("pinned.txt:generic-api-key:9", {"pinned.txt": "one\ntwo\n"})
        self.assertEqual(len(problems), 1)
        self.assertIn("past the end of pinned.txt (2 lines)", problems[0])

    def test_in_range_pin_is_accepted(self):
        self.assertEqual(
            self.check("pinned.txt:generic-api-key:2", {"pinned.txt": "one\ntwo\n"}), []
        )

    def test_first_and_last_line_are_both_in_range(self):
        for line in (1, 3):
            with self.subTest(line=line):
                self.assertEqual(
                    self.check(
                        f"pinned.txt:generic-api-key:{line}",
                        {"pinned.txt": "one\ntwo\nthree\n"},
                    ),
                    [],
                )

    def test_line_zero_is_refused(self):
        problems = self.check("pinned.txt:generic-api-key:0", {"pinned.txt": "one\n"})
        self.assertEqual(len(problems), 1)
        self.assertIn("not a 1-based line number", problems[0])

    def test_malformed_pin_is_reported_not_raised(self):
        problems = self.check("not-a-pin", {"kept.txt": "x\n"})
        self.assertEqual(len(problems), 1)
        self.assertIn("path:rule:line fingerprint", problems[0])

    def test_without_git_the_checkout_is_the_fallback(self):
        # tracked=None means no git binary; existence in the checkout decides,
        # so a pin naming a missing file is still refused.
        tree = FixtureTree({"kept.txt": "x\n"})
        self.addCleanup(tree.close)
        problems = guard.check_pin("no/such/file.rs:generic-api-key:1", None, tree.root)
        self.assertEqual(len(problems), 1)
        self.assertIn("does not exist in this checkout", problems[0])


class ValidatePinsTests(unittest.TestCase):
    def validate(self, pins, files):
        tree = FixtureTree(files)
        self.addCleanup(tree.close)
        return guard.validate_pins(pins, tree.tracked, tree.root)

    def test_duplicates_are_refused(self):
        errors = self.validate(
            ["pinned.txt:generic-api-key:1", "pinned.txt:generic-api-key:1"],
            {"pinned.txt": "one\n"},
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("duplicated pin", errors[0])

    def test_every_problem_is_reported_not_just_the_first(self):
        errors = self.validate(
            [
                "no/such/one.rs:generic-api-key:1",
                "no/such/two.rs:generic-api-key:1",
                "also-missing",
            ],
            {"kept.txt": "x\n"},
        )
        self.assertEqual(len(errors), 3)

    def test_a_clean_set_has_no_errors(self):
        self.assertEqual(
            self.validate(
                ["pinned.txt:generic-api-key:1"], {"pinned.txt": "one\ntwo\n"}
            ),
            [],
        )


class RepositoryPinSetTests(unittest.TestCase):
    """The committed pin set must satisfy the guard it ships with."""

    def test_committed_pins_pass(self):
        self.assertEqual(guard.validate_pins(guard.read_pins()), [])

    def test_every_committed_pin_is_fingerprint_shaped(self):
        for pin in guard.read_pins():
            with self.subTest(pin=pin):
                path, rule, line = guard.parse_pin(pin)
                self.assertTrue(path)
                self.assertTrue(rule)
                self.assertGreaterEqual(line, 1)

    @unittest.skipUnless(shutil.which("git"), "git not installed in this image")
    def test_no_committed_pin_names_an_untracked_file(self):
        tracked = guard.tracked_files()
        self.assertIsNotNone(tracked)
        for pin in guard.read_pins():
            path, _rule, _line = guard.parse_pin(pin)
            with self.subTest(pin=pin):
                self.assertIn(path, tracked)


if __name__ == "__main__":
    unittest.main()
