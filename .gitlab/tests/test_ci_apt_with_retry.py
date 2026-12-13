#!/usr/bin/env python3
"""Exercise the snapshot apt retry helper without contacting Debian."""

import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / ".gitlab/scripts/ci-apt-with-retry.sh"

# The retry tests drive the real `timeout`, so their bounds have to be short to
# stay fast -- but a bound that short cannot survive a loaded CI runner: python
# startup plus a few file writes can exceed it, and `timeout` then kills an
# invocation that was never meant to hang. That is what made
# test_hung_update_times_out_and_is_retried see two retries on job 251869.
# The margins below are the contract for the hung cases: the injected stall
# must outlast the bound, and the bound must outlast ordinary runner jitter.
HANG_SECONDS = 20
TIMEOUT_SECONDS = 10


class CiAptWithRetryTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(dir=ROOT)
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for name in ("sh", "grep", "tee", "rm", "timeout"):
            tool = shutil.which(name)
            self.assertIsNotNone(tool, f"required tool {name!r} not found")
            (self.bin / name).symlink_to(tool)

        self.calls = self.root / "apt-calls.jsonl"
        self.sleeps = self.root / "sleeps.txt"
        self.ca_updates = self.root / "ca-updates.txt"
        self.write_shim(
            "sleep",
            f"#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{self.sleeps}'\n",
        )
        self.write_shim(
            "dpkg-query",
            "#!/bin/sh\nprintf '%s\\n' \"${APT_DPKG_VERSION:-2.6.2}\"\n",
        )
        self.write_shim("dpkg", f"""#!{sys.executable}
import re
import sys

if len(sys.argv) != 5 or sys.argv[1] != "--compare-versions" or sys.argv[3] != "ge":
    sys.exit(2)

def version(value):
    match = re.match(r"^[0-9]+(?:\\.[0-9]+)*", value)
    return tuple(int(part) for part in match.group(0).split(".")) if match else ()

sys.exit(0 if version(sys.argv[2]) >= version(sys.argv[4]) else 1)
""")
        self.write_shim(
            "update-ca-certificates",
            f"#!/bin/sh\nprintf '%s\\n' refresh >> '{self.ca_updates}'\n",
        )
        self.write_shim("apt-get", f"""#!{sys.executable}
import json
import os
import pathlib
import sys
import time

args = sys.argv[1:]
with open(os.environ["APT_CALLS"], "a") as log:
    log.write(json.dumps(args) + "\\n")
state = pathlib.Path(os.environ["APT_STATE"])
prior = int(state.read_text().strip()) if state.exists() else 0
count = prior + 1
state.write_text(str(count))
mode = os.environ.get("APT_MODE", "ok")
install = "install" in args
bootstrap = install and args[-1] == "apt"
# The stall is gated on the invocation itself, never on the invocation count:
# a count-derived hang fires on the wrong call whenever `timeout` kills an
# earlier one before it could record, which under a loaded runner turned a
# one-retry test into a two-retry test (job 251869). "Once" is a marker file
# claimed with O_EXCL, so exactly one invocation stalls no matter how many
# get killed, and none stalls when the marker is already taken.
hang = os.environ.get("APT_HANG")
if hang:
    verb, _, selector = hang.partition(":")
    # apt-get is invoked with leading -o options, so the subcommand is matched
    # as an argument rather than as argv[0]. An empty selector means "any".
    if verb in args and (not selector or selector in args):
        marker = pathlib.Path(os.environ["APT_HANG_MARKER"])
        try:
            os.close(os.open(marker, os.O_CREAT | os.O_EXCL | os.O_WRONLY))
        except FileExistsError:
            pass
        else:
            time.sleep(float(os.environ.get("APT_HANG_SECONDS", "2")))
if install and (mode == "fail_snapshot_always" or (mode == "fail_snapshot_once" and prior == 1)):
    print("E: Failed to fetch https://snapshot.debian.org/archive/debian/pool/python3.deb  504  Gateway Timeout", file=sys.stderr)
    sys.exit(100)
if install and not bootstrap and mode == "fail_package":
    print("E: Unable to locate package python3", file=sys.stderr)
    sys.exit(100)
""")
        # The timeout budget is the thing under test, so nothing may widen it:
        # a CI runner that exports these would otherwise make an injected hang
        # outlast the bound and silently turn a retry test into a no-op.
        self.env = {
            key: value
            for key, value in os.environ.items()
            if key not in ("CI_APT_UPDATE_TIMEOUT", "CI_APT_INSTALL_TIMEOUT")
        }
        self.env.update(
            {
                "PATH": str(self.bin),
                "APT_CALLS": str(self.calls),
                "APT_STATE": str(self.root / "apt-count"),
                "APT_HANG_MARKER": str(self.root / "apt-hang-fired"),
                "CI_JOB_ID": "2",
                "CI_PROJECT_DIR": str(self.root),
            }
        )

    def write_shim(self, name, source):
        path = self.bin / name
        path.write_text(source, encoding="utf-8")
        path.chmod(0o755)

    def run_apt(self, mode="ok"):
        self.env["APT_MODE"] = mode
        return subprocess.run(
            ["sh", str(SCRIPT), "ca-certificates", "python3"],
            cwd=self.root,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=30 + HANG_SECONDS,
        )

    def apt_calls(self):
        return [json.loads(line) for line in self.calls.read_text().splitlines()]

    def recorded_sleeps(self):
        if not self.sleeps.exists():
            return []
        return [int(line) for line in self.sleeps.read_text().split()]

    def assert_attempt_files_removed(self):
        self.assertFalse((self.root / ".ci-apt-attempt.log").exists())
        self.assertFalse((self.root / ".ci-apt-attempt.rc").exists())

    def test_success_bootstraps_fixed_apt_then_retries_packages(self):
        result = self.run_apt()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.apt_calls()
        self.assertEqual(len(calls), 3)
        self.assertIn("update", calls[0])
        self.assertIn("Acquire::Check-Valid-Until=false", calls[0])
        self.assertIn("--error-on=any", calls[0])
        self.assertEqual(calls[1][-1], "apt")
        self.assertEqual(calls[2][-2:], ["ca-certificates", "python3"])
        for call in calls[:2]:
            self.assertIn("Acquire::Retries=0", call)
        self.assertIn("Acquire::Retries=3", calls[2])
        for call in calls:
            self.assertIn("Acquire::https::Timeout=60", call)
        self.assertEqual(self.ca_updates.read_text().splitlines(), ["refresh"])
        self.assertEqual(self.recorded_sleeps(), [])
        self.assert_attempt_files_removed()

    def test_snapshot_fetch_failure_is_retried(self):
        result = self.run_apt("fail_snapshot_once")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.apt_calls()), 5)
        self.assertEqual(self.recorded_sleeps(), [122])
        self.assertIn("transient snapshot.debian.org failure (attempt 1/3)", result.stderr)
        self.assert_attempt_files_removed()

    def test_hung_update_times_out_and_is_retried(self):
        self.env["CI_APT_UPDATE_TIMEOUT"] = str(TIMEOUT_SECONDS)
        self.env["APT_HANG"] = "update:"
        self.env["APT_HANG_SECONDS"] = str(HANG_SECONDS)
        result = self.run_apt("hang_update_once")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.apt_calls()), 4)
        self.assertEqual(self.recorded_sleeps(), [122])
        self.assertIn("transient snapshot.debian.org failure (attempt 1/3)", result.stderr)
        self.assert_attempt_files_removed()

    def test_hung_install_times_out_and_is_retried(self):
        self.env["CI_APT_INSTALL_TIMEOUT"] = str(TIMEOUT_SECONDS)
        self.env["APT_HANG"] = "install:apt"
        self.env["APT_HANG_SECONDS"] = str(HANG_SECONDS)
        result = self.run_apt("hang_install_once")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.apt_calls()), 5)
        self.assertEqual(self.recorded_sleeps(), [122])
        self.assertIn("transient snapshot.debian.org failure (attempt 1/3)", result.stderr)
        self.assert_attempt_files_removed()

    def test_timeout_ladder_fits_inside_lint_runner_hour(self):
        # Both installs share one 600 s timeout per attempt. Three attempts at
        # 240 s update + 600 s install, plus both maximum backoffs and jitter,
        # leave 602 s for the rest of worker-kimi-ts.
        self.assertEqual(3 * (240 + 600) + 120 + 300 + 2 * 29, 2998)
        self.assertLess(3 * (240 + 600) + 120 + 300 + 2 * 29, 3600)

    def test_persistent_snapshot_failure_exhausts_three_attempts(self):
        result = self.run_apt("fail_snapshot_always")
        self.assertEqual(result.returncode, 100)
        self.assertEqual(len(self.apt_calls()), 6)
        self.assertEqual(self.recorded_sleeps(), [122, 302])
        self.assertIn("failure (attempt 1/3)", result.stderr)
        self.assertIn("failure (attempt 2/3)", result.stderr)
        self.assertIn("attempt 3/3 failed (exit 100); not retrying", result.stderr)
        self.assert_attempt_files_removed()

    def test_package_resolution_failure_is_not_retried(self):
        result = self.run_apt("fail_package")
        self.assertEqual(result.returncode, 100)
        self.assertEqual(len(self.apt_calls()), 3)
        self.assertEqual(self.recorded_sleeps(), [])
        self.assertIn("attempt 1/3 failed (exit 100); not retrying", result.stderr)
        self.assertNotIn("retrying after a transient", result.stderr)
        self.assert_attempt_files_removed()

    def test_unfixed_installed_apt_fails_closed(self):
        self.env["APT_DPKG_VERSION"] = "2.6.1"
        result = self.run_apt()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(self.apt_calls()), 2)
        self.assertEqual(self.recorded_sleeps(), [])
        self.assertIn("attempt 1/3 failed (exit 1); not retrying", result.stderr)
        self.assertFalse(self.ca_updates.exists())
        self.assert_attempt_files_removed()

    def test_newer_apt_satisfies_the_security_floor(self):
        self.env["APT_DPKG_VERSION"] = "2.6.3"
        result = self.run_apt()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.apt_calls()), 3)
        self.assert_attempt_files_removed()


if __name__ == "__main__":
    unittest.main()
