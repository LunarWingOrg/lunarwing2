#!/usr/bin/env python3
"""WI#1097 acceptance item 3: the built-image ssh gate must be observed to fail.

Every socket-enabled lane ships an ssh client, so `worker-<lane>-ssh-probe` has
only ever gone green on a real image. The control this file tests is what turns
"the gate has never failed" into "the gate cannot fail, and here is the proof":
it derives a clientless export from the candidate's own rootfs and requires the
production probe to refuse it.

The tests below pin the three properties that make the control real rather than
a restatement of the probe's own unit tests — the image is the candidate's, the
probe is the production one, and the lane is derived from the helper — plus the
failure modes that would silently turn the control back into a no-op.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import pathlib
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
CONTROL = ROOT / ".gitlab/scripts/negative-control-worker-ssh-client.py"
PROBE_TESTS = ROOT / ".gitlab/tests/test_worker_ssh_client_probe.py"
PATH_VALUE = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

sys.dont_write_bytecode = True


def load(path: pathlib.Path, name: str):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def load_control():
    return load(CONTROL, "negative_control_worker_ssh_client")


def load_fixtures():
    """The probe suite's ELF builder, so fixtures are real runnable clients."""
    return load(PROBE_TESTS, "worker_ssh_client_probe_fixtures")


def shipped_export(fixtures, path: pathlib.Path, *, client: bool = True,
                   runtime: bool = True) -> pathlib.Path:
    """A rootfs shaped like a socket lane's: a client plus its loader."""
    entries = {
        "usr": ("dir", 0o755),
        "usr/bin": ("dir", 0o755),
        "usr/bin/git": ("file", 0o755, b"git"),
    }
    if client:
        entries["usr/bin/ssh"] = ("file", 0o755, fixtures.build_elf())
    if runtime:
        entries.update({
            "lib64": ("dir", 0o755),
            "lib64/ld-linux-x86-64.so.2": ("file", 0o755, b"\x7fELF loader"),
            "lib": ("dir", 0o755),
            "lib/libc.so.6": ("file", 0o755, b"\x7fELF libc"),
        })
    fixtures.write_tar(path, entries)
    return path


class NegativeControlTests(unittest.TestCase):
    """The control must refuse a clientless export of a real lane's rootfs."""

    def setUp(self):
        self.control = load_control()
        self.fixtures = load_fixtures()
        self.probe = self.control.load_probe()
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = pathlib.Path(self.temporary.name)

    def run_control(self, archive: pathlib.Path, lane: str = "pebble",
                    path_value: str = PATH_VALUE) -> tuple[int, str]:
        """Run the control, returning (exit code, combined output)."""
        captured = io.StringIO()
        try:
            with contextlib.redirect_stdout(captured), contextlib.redirect_stderr(captured):
                self.control.run_negative_control(self.probe, archive, path_value, lane)
        except SystemExit as refusal:
            return refusal.code or 0, captured.getvalue()
        return 0, captured.getvalue()

    def test_shipped_export_is_refused_once_the_client_is_removed(self):
        archive = shipped_export(self.fixtures, self.root / "rootfs.tar")
        code, output = self.run_control(archive)
        self.assertEqual(code, 0, output)
        self.assertIn("control: the shipped export satisfies the probe", output)
        self.assertIn("PASSED: the probe refused the derived export", output)
        self.assertIn("ssh negative control PASSED", output)

    def test_both_shapes_are_exercised(self):
        # The two shapes fail at different points: absence and usability. A
        # control that only exercised absence would leave the usability half of
        # the gate unproven, which is the half that catches a broken client.
        archive = shipped_export(self.fixtures, self.root / "rootfs.tar")
        code, output = self.run_control(archive)
        self.assertEqual(code, 0, output)
        self.assertIn("negative control [no client]", output)
        self.assertIn("negative control [unusable client]", output)
        self.assertIn("the derived export still resolves", output)

    def test_unusable_shape_still_resolves_a_client(self):
        # Guard against the shape degenerating into the absence one: if removing
        # the loader dependencies also removed the client, the control would
        # prove the same refusal twice.
        archive = shipped_export(self.fixtures, self.root / "rootfs.tar")
        members = self.probe.load_members(archive)
        clients = self.control.client_names(self.probe, members, PATH_VALUE)
        self.assertEqual(clients, ["usr/bin/ssh"])
        dependencies = self.control.dependency_names(self.probe, archive, members, clients)
        self.assertIn("lib64/ld-linux-x86-64.so.2", dependencies)
        self.assertIn("lib/libc.so.6", dependencies)
        self.assertNotIn("usr/bin/ssh", dependencies)

    def test_a_probe_that_cannot_fail_fails_the_control(self):
        # The whole point: if the gate stopped discriminating, this job must go
        # red. A control that reported success on an accepting probe would
        # certify the hole the item exists to close.
        archive = shipped_export(self.fixtures, self.root / "rootfs.tar")
        self.probe.check_archive = lambda archive, path_value: "/usr/bin/ssh"
        code, output = self.run_control(archive)
        self.assertEqual(code, 1, output)
        self.assertIn("NEGATIVE CONTROL FAILED", output)

    def test_a_refusal_for_the_wrong_reason_fails_the_control(self):
        # Shape 2 must be refused for usability, not for absence: otherwise the
        # control claims to prove the usability half while only exercising the
        # presence half.
        archive = shipped_export(self.fixtures, self.root / "rootfs.tar")
        real = self.probe.check_archive
        real_die = self.probe.die

        def refuse_as_absent(archive_path, path_value):
            real_die("built image carries no executable ssh on PATH")

        self.probe.check_archive = refuse_as_absent
        captured = io.StringIO()
        try:
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(captured):
                self.control.expect_refusal(
                    self.probe, archive, PATH_VALUE, "pebble",
                    "unusable client", "cannot run",
                )
        except SystemExit as refusal:
            self.assertEqual(refusal.code, 1)
            self.assertIn("not for the reason that shape exists to prove", captured.getvalue())
        else:
            self.fail("a refusal for the wrong reason was accepted")
        self.probe.check_archive = real

    def test_a_lane_that_never_shipped_a_client_is_refused(self):
        # The control cannot prove a refusal the real probe job has not already
        # reported: a lane whose shipped export has no client is the probe job's
        # failure to report, not this job's to swallow.
        archive = shipped_export(self.fixtures, self.root / "rootfs.tar", client=False)
        code, output = self.run_control(archive)
        self.assertEqual(code, 1, output)
        self.assertIn("does not satisfy the ssh probe", output)

    def test_a_client_with_no_loader_dependencies_is_refused(self):
        # A statically linked client is present, runnable and passes the probe,
        # but names no interpreter or DT_NEEDED library — so the unusable shape
        # would remove nothing and prove nothing. The control refuses rather than
        # reporting a vacuous pass.
        entries = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/bin/ssh": ("file", 0o755, self.fixtures.build_elf(interp="", needed=())),
        }
        archive = self.root / "static.tar"
        self.fixtures.write_tar(archive, entries)
        code, output = self.run_control(archive)
        self.assertEqual(code, 1, output)
        self.assertIn("would remove nothing", output)

    def test_a_shipped_export_that_already_fails_the_probe_is_refused(self):
        # A lane whose shipped export cannot satisfy the probe is the probe job's
        # failure to report; this control must not swallow it by treating the
        # already-broken export as its own negative control.
        archive = shipped_export(self.fixtures, self.root / "rootfs.tar", runtime=False)
        code, output = self.run_control(archive)
        self.assertEqual(code, 1, output)
        self.assertIn("does not satisfy the ssh probe", output)

    def test_a_missing_or_empty_export_is_refused(self):
        code, output = self.run_control(self.root / "absent.tar")
        self.assertEqual(code, 1, output)
        self.assertIn("is missing or empty", output)

    def test_client_names_cover_symlinked_clients(self):
        # A distro client reached through a symlink must be removed along with
        # what it points at, or the control would stay green while the lane
        # still ships a usable client.
        entries = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/bin/ssh": ("link", "ssh-client"),
            "usr/bin/ssh-client": ("file", 0o755, self.fixtures.build_elf()),
        }
        archive = self.root / "symlinked.tar"
        self.fixtures.write_tar(archive, entries)
        members = self.probe.load_members(archive)
        names = self.control.client_names(self.probe, members, "/usr/bin")
        self.assertIn("usr/bin/ssh-client", names)


class NegativeControlLaneTests(unittest.TestCase):
    """The lane set must come from the helper, and only socket lanes qualify."""

    def setUp(self):
        self.control = load_control()

    def test_lane_set_comes_from_the_mt_admin_helper(self):
        lanes = self.control.socket_lanes()
        self.assertTrue(lanes, "the production allowlist could not be read")
        self.assertLessEqual({"opencode", "opencode2", "pebble"}, set(lanes))

    def test_an_excluded_lane_is_refused_as_a_control_target(self):
        # A control on kimi or lunardepth would exercise the probe's skip path
        # instead of its refusal path, so it proves nothing and must not run.
        self.assertNotIn("kimi", self.control.socket_lanes())
        with tempfile.TemporaryDirectory() as temporary:
            captured = io.StringIO()
            with contextlib.redirect_stderr(captured), self.assertRaises(SystemExit) as caught:
                self.control.main([
                    "--lane", "kimi", "--archive",
                    str(pathlib.Path(temporary) / "rootfs.tar"), "--path", "/usr/bin",
                ])
            self.assertEqual(caught.exception.code, 1)
            self.assertIn("does not receive SSH_AUTH_SOCK", captured.getvalue())


class NegativeControlWiringTests(unittest.TestCase):
    """The control must be in the protected pipeline and hard-needed by promotion."""

    @classmethod
    def setUpClass(cls):
        cls.control = load_control()
        cls.containers = (ROOT / ".gitlab/ci/containers.yml").read_text(encoding="utf-8")

    def test_every_socket_lane_has_a_control_job(self):
        for lane in self.control.socket_lanes():
            with self.subTest(lane=lane):
                self.assertIn(f"worker-{lane}-ssh-negative-control:", self.containers)
                self.assertIn(
                    f"    - job: worker-{lane}-ssh-negative-control\n      artifacts: false\n",
                    self.containers,
                )

    def test_control_is_not_optional(self):
        self.assertIn(".worker-ssh-negative-control:", self.containers)
        self.assertIn("      allow_failure: false\n", self.containers)

    def test_control_runs_the_control_script(self):
        self.assertIn("negative-control-worker-ssh-client.py", self.containers)

    def test_control_script_reads_the_helper_and_runs_the_probe(self):
        source = CONTROL.read_text(encoding="utf-8")
        self.assertIn("worker_ssh_agent_lanes", source)
        self.assertIn("check_archive", source)
        self.assertIn("verify-worker-ssh-client.py", source)


if __name__ == "__main__":
    unittest.main()
