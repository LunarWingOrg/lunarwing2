#!/usr/bin/env python3
"""Regression coverage for WI#566's two-pass current-tree secret scan."""

import os
import pathlib
import shlex
import shutil
import stat
import subprocess
import tempfile
import tomllib
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / ".gitlab/scripts/scan-secrets.sh"
CONFIG = ROOT / ".gitlab/gitleaks-vendor.toml"
IGNORE = ROOT / ".gitleaksignore"

GITLEAKS_STUB = """#!/usr/bin/env bash
set -euo pipefail
count=0
if [[ -f "$STUB_STATE/count" ]]; then
    count=$(<"$STUB_STATE/count")
fi
count=$((count + 1))
printf '%s\\n' "$count" > "$STUB_STATE/count"
printf '%s\\n' "$*" >> "$STUB_STATE/calls"
if ((count == 1)); then
    [[ ! -e ic/vendor ]] || exit 91
    [[ "$*" == "dir --redact=100 --no-banner --no-color ." ]] || exit 92
    exit "${STUB_PRIMARY_RESULT:-0}"
fi
if ((count == 2)); then
    [[ -f ic/vendor/crate/lib.rs ]] || exit 93
    [[ -f .gitlab/gitleaks-vendor.toml ]] || exit 94
    expected="dir --redact=100 --no-banner --no-color --config $PWD/.gitlab/gitleaks-vendor.toml ic/vendor"
    [[ "$*" == "$expected" ]] || exit 95
    exit "${STUB_VENDOR_RESULT:-0}"
fi
exit 96
"""

# Stubs that live in a private bin directory the script cannot shadow. Each
# keeps its own invocation counter under $STUB_STATE and records the arguments
# it was called with, so tests can arm a specific call to fail.
STUB_HEADER = """#!/usr/bin/env bash
state="${STUB_STATE:?}"
count=0
if [[ -f "$state/$STUB_NAME-count" ]]; then
    count=$(<"$state/$STUB_NAME-count")
fi
count=$((count + 1))
printf '%s\\n' "$count" > "$state/$STUB_NAME-count"
printf '%s\\n' "$*" >> "$state/$STUB_NAME-calls"
cd /
"""

MKTEMP_STUB = (
    STUB_HEADER
    + """if [[ -e "$state/mktemp-$count" ]]; then
    exit "$(<"$state/mktemp-$count")"
fi
real=""
for candidate in /usr/bin/mktemp /bin/mktemp; do
    if [[ -x "$candidate" ]]; then
        real="$candidate"
        break
    fi
done
exec "$real" "$@"
"""
)

RM_STUB = (
    STUB_HEADER
    + """target=""
for arg in "$@"; do
    case "$arg" in
        -*) continue ;;
        *) target="$arg" ;;
    esac
done
if [[ -n "$target" && -e "$state/rm-$count" ]]; then
    exit 1
fi
exec /bin/rm "$@"
"""
)

# "Directory not empty" is what the four failed CI jobs reported.
RM_ENOTEMPTY_STUB = (
    STUB_HEADER
    + """target=""
for arg in "$@"; do
    case "$arg" in
        -*) continue ;;
        *) target="$arg" ;;
    esac
done
if [[ -n "$target" && -e "$state/rm-$count" ]]; then
    echo "rm: cannot remove '$target': Directory not empty" >&2
    exit 1
fi
exec /bin/rm "$@"
"""
)


class VendorConfigTests(unittest.TestCase):
    def test_only_fixture_heavy_default_rules_are_disabled(self):
        config = tomllib.loads(CONFIG.read_text(encoding="utf-8"))
        self.assertTrue(config["extend"]["useDefault"])
        self.assertEqual(
            set(config["extend"]["disabledRules"]),
            {"generic-api-key", "pkcs12-file", "private-key"},
        )
        self.assertNotIn("allowlists", config)

    def test_vendor_suppressions_are_exact_fingerprints(self):
        entries = [
            line
            for line in IGNORE.read_text(encoding="utf-8").splitlines()
            if line.startswith("ic/vendor/")
        ]
        self.assertTrue(entries)
        for entry in entries:
            path, rule, line_number = entry.rsplit(":", 2)
            with self.subTest(entry=entry):
                self.assertTrue(path.startswith("ic/vendor/"))
                self.assertFalse(set(path) & set("*?[]"))
                self.assertTrue(rule)
                self.assertTrue(line_number.isdigit())


@unittest.skipUnless(
    shutil.which("git") and shutil.which("bash"), "git/bash not available"
)
class ScanSecretsTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.base = pathlib.Path(temporary.name)
        self.root = self.base / "repo"
        (self.root / ".gitlab").mkdir(parents=True)
        (self.root / "ic/vendor/crate").mkdir(parents=True)
        shutil.copy(CONFIG, self.root / ".gitlab/gitleaks-vendor.toml")
        shutil.copy(IGNORE, self.root / ".gitleaksignore")
        (self.root / "ic/vendor/crate/lib.rs").write_text(
            "pub fn fixture() {}\n", encoding="utf-8"
        )
        (self.root / "README.md").write_text("fixture\n", encoding="utf-8")
        self.run_git("init", "-q")
        self.run_git("config", "user.name", "CI Test")
        self.run_git("config", "user.email", "ci-test@example.invalid")
        self.run_git("add", ".")
        self.run_git(
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fixture",
        )
        self.state = self.base / "state"
        self.state.mkdir()
        self.tmpdir = self.base / "tmp"
        self.tmpdir.mkdir()
        self.bin = self.base / "bin"
        self.bin.mkdir()
        stub = self.bin / "gitleaks"
        stub.write_text(GITLEAKS_STUB, encoding="utf-8")
        stub.chmod(stub.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        # The stubs below live outside self.bin so the script cannot shadow
        # them from the front of PATH.
        self.stub_bin = self.base / "stub-bin"
        self.stub_bin.mkdir()

    def write_stub(self, name, body):
        path = self.stub_bin / name
        path.write_text(body, encoding="utf-8")
        path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        return path

    def inject(self, **failures):
        """Arm the next failing invocation of a stubbed tool."""
        for key, value in failures.items():
            (self.state / key).write_text(str(value), encoding="utf-8")

    def leftover_roots(self, result):
        """Temporary roots the script created and failed to remove."""
        roots = []
        for line in result.stderr.splitlines():
            if line.startswith("scan-secrets: ERROR: could not remove "):
                roots.append(line.split("scan-secrets: ERROR: could not remove ", 1)[1])
        return roots

    def run_git(self, *args):
        subprocess.run(
            ["git", *args],
            cwd=self.root,
            check=True,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def run_scan(
        self,
        primary_result=0,
        vendor_result=0,
        stubs=(),
        cleanup_attempts=3,
        cleanup_delay=0,
    ):
        env = dict(os.environ)
        env.pop("CI_COMMIT_SHA", None)
        path = os.pathsep.join([str(self.bin), env["PATH"]])
        if stubs:
            path = os.pathsep.join([str(self.stub_bin), path])
        env.update(
            {
                "PATH": path,
                "TMPDIR": str(self.tmpdir),
                "STUB_STATE": str(self.state),
                "STUB_PRIMARY_RESULT": str(primary_result),
                "STUB_VENDOR_RESULT": str(vendor_result),
                "SCAN_SECRETS_CLEANUP_ATTEMPTS": str(cleanup_attempts),
                "SCAN_SECRETS_CLEANUP_DELAY": str(cleanup_delay),
            }
        )
        for name in stubs:
            env["STUB_NAME"] = name
        return subprocess.run(
            ["bash", str(SCRIPT)],
            cwd=self.root,
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )

    def calls(self):
        path = self.state / "calls"
        if not path.exists():
            return []
        return [
            shlex.split(line)
            for line in path.read_text(encoding="utf-8").splitlines()
        ]

    def test_primary_excludes_vendor_and_second_pass_scans_it(self):
        result = self.run_scan()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.calls()
        self.assertEqual(len(calls), 2)
        self.assertEqual(
            calls[0], ["dir", "--redact=100", "--no-banner", "--no-color", "."]
        )
        self.assertEqual(calls[1][-1], "ic/vendor")
        config_arg = calls[1][calls[1].index("--config") + 1]
        self.assertEqual(config_arg.rsplit("/", 1)[-1], CONFIG.name)

    def test_vendor_finding_fails_the_job(self):
        result = self.run_scan(vendor_result=1)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(self.calls()), 2)

    def test_primary_finding_stops_before_vendor_pass(self):
        result = self.run_scan(primary_result=1)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(self.calls()), 1)

    # --- WI#1172: bounded cleanup and exit status -----------------------

    def test_invalid_cleanup_settings_fail_before_allocation(self):
        self.write_stub("mktemp", MKTEMP_STUB)
        for option, invalid_values in (
            ("cleanup_attempts", ("three", 0, "08", 6, "1+1", "")),
            ("cleanup_delay", (6, -1, "1h", "")),
        ):
            for value in invalid_values:
                with self.subTest(option=option, value=value):
                    result = self.run_scan(stubs=("mktemp",), **{option: value})
                    self.assertNotEqual(result.returncode, 0, result.stderr)
                    self.assertIn(f"SCAN_SECRETS_{option.upper()}", result.stderr)
                    self.assertFalse((self.state / "mktemp-count").exists())
                    self.assertEqual(self.calls(), [])
                    self.assertEqual(list(self.tmpdir.iterdir()), [])

    def test_single_attempt_reports_only_the_failed_root(self):
        self.write_stub("rm", RM_ENOTEMPTY_STUB)
        self.inject(**{"rm-1": 1})
        result = self.run_scan(stubs=("rm",), cleanup_attempts=1, cleanup_delay=5)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(len(self.calls()), 2)
        remaining = list(self.tmpdir.iterdir())
        self.assertEqual(len(remaining), 1)
        reports = self.leftover_roots(result)
        self.assertEqual(len(reports), 1)
        self.assertIn(str(remaining[0]), reports[0])

    def test_cleanup_can_recover_on_fifth_attempt(self):
        self.write_stub("rm", RM_ENOTEMPTY_STUB)
        self.inject(**{f"rm-{call}": 1 for call in range(1, 5)})
        result = self.run_scan(stubs=("rm",), cleanup_attempts=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(list(self.tmpdir.iterdir()), [])

    def test_clean_cleanup_removes_both_roots(self):
        self.write_stub("rm", RM_STUB)
        result = self.run_scan(stubs=("rm",))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.calls()), 2)
        self.assertEqual(list(self.tmpdir.iterdir()), [])

    def test_transient_cleanup_failure_recovers_and_cleans(self):
        self.write_stub("rm", RM_ENOTEMPTY_STUB)
        self.inject(**{"rm-1": 1})
        result = self.run_scan(stubs=("rm",), cleanup_delay=1)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.calls()), 2)
        self.assertEqual(list(self.tmpdir.iterdir()), [])
        self.assertEqual(self.leftover_roots(result), [])

    def test_persistent_cleanup_failure_stays_visible(self):
        self.write_stub("rm", RM_ENOTEMPTY_STUB)
        self.inject(**{f"rm-{call}": 1 for call in range(1, 7)})
        result = self.run_scan(stubs=("rm",), cleanup_delay=1)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(len(self.calls()), 2)
        self.assertEqual(len(self.leftover_roots(result)), 2)
        self.assertEqual(len(list(self.tmpdir.iterdir())), 2)

    def test_cleanup_failure_keeps_primary_scan_status(self):
        self.write_stub("rm", RM_ENOTEMPTY_STUB)
        self.inject(**{f"rm-{call}": 1 for call in range(1, 7)})
        result = self.run_scan(primary_result=7, stubs=("rm",), cleanup_delay=1)
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertEqual(len(self.calls()), 1)
        self.assertEqual(len(self.leftover_roots(result)), 2)

    def test_cleanup_failure_keeps_vendor_scan_status(self):
        self.write_stub("rm", RM_ENOTEMPTY_STUB)
        self.inject(**{f"rm-{call}": 1 for call in range(1, 7)})
        result = self.run_scan(vendor_result=8, stubs=("rm",), cleanup_delay=1)
        self.assertEqual(result.returncode, 8, result.stderr)
        self.assertEqual(len(self.calls()), 2)
        self.assertEqual(len(self.leftover_roots(result)), 2)

    def test_parked_vendor_tree_is_removed_with_the_scan_root(self):
        result = self.run_scan(primary_result=7)
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertEqual(len(self.calls()), 1)
        self.assertEqual(list(self.tmpdir.iterdir()), [])

    # --- WI#1172: partial setup -----------------------------------------

    def test_failed_first_allocation_reports_and_scans_nothing(self):
        self.write_stub("mktemp", MKTEMP_STUB)
        self.inject(**{"mktemp-1": 1})
        result = self.run_scan(stubs=("mktemp",))
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("could not allocate a temporary root", result.stderr)
        self.assertEqual(self.calls(), [])
        self.assertEqual(list(self.tmpdir.iterdir()), [])

    def test_failed_second_allocation_removes_the_first_root(self):
        self.write_stub("mktemp", MKTEMP_STUB)
        self.inject(**{"mktemp-2": 23})
        result = self.run_scan(stubs=("mktemp",))
        self.assertEqual(result.returncode, 23, result.stderr)
        self.assertIn("could not allocate a temporary root", result.stderr)
        self.assertEqual(self.calls(), [])
        self.assertEqual(list(self.tmpdir.iterdir()), [])

    def test_allocation_failure_leaves_unrelated_paths_alone(self):
        self.write_stub("mktemp", MKTEMP_STUB)
        self.inject(**{"mktemp-2": 37})
        bystander = self.tmpdir / "bystander"
        bystander.mkdir()
        (bystander / "keep.txt").write_text("keep\n", encoding="utf-8")
        result = self.run_scan(stubs=("mktemp",))
        self.assertEqual(result.returncode, 37, result.stderr)
        self.assertEqual(list(self.tmpdir.iterdir()), [bystander])
        self.assertEqual((bystander / "keep.txt").read_text(encoding="utf-8"), "keep\n")


if __name__ == "__main__":
    unittest.main()
