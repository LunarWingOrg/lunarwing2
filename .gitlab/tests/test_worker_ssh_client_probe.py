#!/usr/bin/env python3
"""WI#1128: the built-image ssh probe must discriminate, not always pass.

A gate that cannot fail is worse than no gate: it certifies the exact hole it
was added to close. These tests build real rootfs tars — the same artifact the
candidate jobs export and the probe reads — and assert the probe refuses the
shapes that let a socket-enabled lane ship without a client, while still
letting a lane that never receives SSH_AUTH_SOCK through untouched.
"""

import contextlib
import importlib.util
import io
import pathlib
import tarfile
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
PROBE = ROOT / ".gitlab/scripts/verify-worker-ssh-client.py"
PATH_VALUE = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"


def load_probe():
    spec = importlib.util.spec_from_file_location("verify_worker_ssh_client", PROBE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def write_tar(path: pathlib.Path, entries: dict[str, tuple]) -> None:
    """entries: name -> ("file", mode) | ("dir", mode) | ("link", target)
    | ("hardlink", target)."""
    with tarfile.open(path, "w") as tar:
        for name, (kind, value) in entries.items():
            member = tarfile.TarInfo(name)
            member.uid = member.gid = 0
            if kind == "dir":
                member.type = tarfile.DIRTYPE
                member.mode = value
                tar.addfile(member)
            elif kind == "file":
                member.type = tarfile.REGTYPE
                member.mode = value
                member.size = 4
                tar.addfile(member, io.BytesIO(b"x" * 4))
            elif kind == "hardlink":
                member.type = tarfile.LNKTYPE
                member.linkname = value
                member.mode = 0o755
                tar.addfile(member)
            else:
                member.type = tarfile.SYMTYPE
                member.linkname = value
                member.mode = 0o777
                tar.addfile(member)


class BuiltImageSshProbeTests(unittest.TestCase):
    def setUp(self):
        self.module = load_probe()
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = pathlib.Path(self.temporary.name)
        self.shipped = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/bin/git": ("file", 0o755),
            "usr/bin/ssh": ("file", 0o755),
        }

    def archive(self, entries: dict[str, tuple], name: str = "rootfs.tar") -> pathlib.Path:
        path = self.root / name
        write_tar(path, entries)
        return path

    def assert_refused(self, entries: dict[str, tuple], fragment: str, path_value: str = PATH_VALUE):
        archive = self.archive(entries)
        with contextlib.redirect_stderr(io.StringIO()) as stderr, \
                self.assertRaises(SystemExit) as caught:
            self.module.check_archive(archive, path_value)
        self.assertEqual(caught.exception.code, 1)
        self.assertIn(fragment, stderr.getvalue())

    def test_shipped_client_passes(self):
        archive = self.archive(self.shipped)
        self.assertEqual(self.module.check_archive(archive, PATH_VALUE), "/usr/bin/ssh")

    def test_missing_client_is_refused(self):
        # The hole this gate closes: a lane handed SSH_AUTH_SOCK whose image
        # carries no ssh at all.
        entries = {name: value for name, value in self.shipped.items() if not name.endswith("/ssh")}
        self.assert_refused(entries, "carries no executable ssh")

    def test_builder_stage_client_is_not_in_the_export(self):
        # The discarded-stage variant: the tar is the runtime filesystem, so a
        # client installed in a stage the image never copies is simply absent.
        entries = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/bin/git": ("file", 0o755),
            "build/openssh-client": ("file", 0o755),
        }
        self.assert_refused(entries, "carries no executable ssh")

    def test_non_executable_client_is_refused(self):
        # `command -v ssh` inside the image resolves through PATH, and the
        # binary must be runnable; a mode-0644 file would fail at fork.
        entries = dict(self.shipped)
        entries["usr/bin/ssh"] = ("file", 0o644)
        self.assert_refused(entries, "carries no executable ssh")

    def test_directory_named_ssh_is_refused(self):
        entries = dict(self.shipped)
        entries["usr/bin/ssh"] = ("dir", 0o755)
        self.assert_refused(entries, "carries no executable ssh")

    def test_client_outside_the_image_path_is_refused(self):
        # An ssh the image's own PATH never reaches is not a usable client.
        entries = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "opt": ("dir", 0o755),
            "opt/ssh": ("file", 0o755),
        }
        self.assertEqual(self.module.check_archive(self.archive(entries), "/opt"), "/opt/ssh")
        self.assert_refused(entries, "carries no executable ssh", path_value="/usr/bin")

    def test_symlinked_client_resolves_like_command_v_would(self):
        entries = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/lib": ("dir", 0o755),
            "usr/lib/ssh": ("file", 0o755),
            "usr/bin/ssh": ("link", "../lib/ssh"),
        }
        archive = self.archive(entries)
        self.assertEqual(self.module.check_archive(archive, "/usr/bin"), "/usr/lib/ssh")

    def test_hardlinked_client_counts_as_a_client(self):
        # A package that hardlinks its client into /usr/bin ships a usable
        # binary; refusing it would fail a lane that is in fact fine.
        entries = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/lib": ("dir", 0o755),
            "usr/lib/ssh": ("file", 0o755),
            "usr/bin/ssh": ("hardlink", "usr/lib/ssh"),
        }
        archive = self.archive(entries)
        self.assertEqual(self.module.check_archive(archive, "/usr/bin"), "/usr/bin/ssh")

    def test_first_path_directory_wins(self):
        entries = {
            "usr": ("dir", 0o755),
            "usr/local/bin": ("dir", 0o755),
            "usr/local/bin/ssh": ("file", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/bin/ssh": ("file", 0o755),
        }
        archive = self.archive(entries)
        self.assertEqual(self.module.check_archive(archive, PATH_VALUE), "/usr/local/bin/ssh")

    def test_unapplied_whiteout_is_refused(self):
        # A whiteout in the export would let the archive claim a path exists
        # when a later layer deleted it; a probe that cannot trust the export
        # must fail rather than pass.
        entries = dict(self.shipped)
        entries["usr/bin/.wh.ssh"] = ("file", 0o644)
        self.assert_refused(entries, "unapplied whiteout")

    def test_missing_or_empty_export_is_refused(self):
        for archive in (self.root / "absent.tar", self.root / "empty.tar"):
            with self.subTest(archive=archive.name):
                if archive.name == "empty.tar":
                    archive.write_bytes(b"")
                with contextlib.redirect_stderr(io.StringIO()) as stderr, \
                        self.assertRaises(SystemExit) as caught:
                    self.module.check_archive(archive, PATH_VALUE)
                self.assertEqual(caught.exception.code, 1)
                self.assertIn("missing or empty", stderr.getvalue())

    def test_non_canonical_path_entry_is_refused(self):
        with contextlib.redirect_stderr(io.StringIO()) as stderr, \
                self.assertRaises(SystemExit) as caught:
            self.module.check_archive(self.archive(self.shipped), "relative/bin")
        self.assertEqual(caught.exception.code, 1)
        self.assertIn("non-canonical", stderr.getvalue())

    def test_empty_path_is_refused(self):
        with contextlib.redirect_stderr(io.StringIO()) as stderr, \
                self.assertRaises(SystemExit) as caught:
            self.module.check_archive(self.archive(self.shipped), "")
        self.assertEqual(caught.exception.code, 1)
        self.assertIn("PATH is empty", stderr.getvalue())


class LaneAllowlistTests(unittest.TestCase):
    """Acceptance item 2: the lane set comes from the production helper, and a
    lane that does not receive the socket is not forced to ship a client."""

    def setUp(self):
        self.module = load_probe()

    def test_enabled_lanes_come_from_the_mt_admin_helper(self):
        lanes = self.module.socket_lanes()
        self.assertTrue(lanes, "the production allowlist could not be read")
        self.assertLessEqual({"opencode", "opencode2", "pebble"}, set(lanes))

    def test_excluded_lanes_keep_their_exclusions(self):
        lanes = self.module.socket_lanes()
        for lane in ("kimi", "lunardepth"):
            with self.subTest(lane=lane):
                self.assertNotIn(lane, lanes)

    def test_excluded_lane_without_a_client_still_passes(self):
        # kimi and lunardepth never receive SSH_AUTH_SOCK, so their probe jobs
        # must pass on an export with no ssh rather than fail.
        with tempfile.TemporaryDirectory() as temporary:
            archive = pathlib.Path(temporary) / "rootfs.tar"
            write_tar(archive, {"usr": ("dir", 0o755), "usr/bin": ("dir", 0o755)})
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                self.assertEqual(
                    self.module.main(["--lane", "kimi", "--archive", str(archive), "--path", "/usr/bin"]),
                    0,
                )
            self.assertIn("does not receive SSH_AUTH_SOCK", stdout.getvalue())

    def test_enabled_lane_without_a_client_fails_end_to_end(self):
        # Negative control for the whole gate: same export, a lane the helper
        # enables, and the probe must exit non-zero.
        with tempfile.TemporaryDirectory() as temporary:
            archive = pathlib.Path(temporary) / "rootfs.tar"
            write_tar(archive, {"usr": ("dir", 0o755), "usr/bin": ("dir", 0o755)})
            with contextlib.redirect_stderr(io.StringIO()) as stderr, \
                    self.assertRaises(SystemExit) as caught:
                self.module.main(["--lane", "pebble", "--archive", str(archive), "--path", "/usr/bin"])
            self.assertEqual(caught.exception.code, 1)
            self.assertIn("carries no executable ssh", stderr.getvalue())

    def test_path_is_read_from_the_image_config_when_not_supplied(self):
        self.assertEqual(
            self.module.path_from_config({"config": {"Env": ["PATH=/usr/bin:/bin", "HOME=/root"]}}),
            "/usr/bin:/bin",
        )
        self.assertEqual(self.module.path_from_config({"config": {"Env": []}}), self.module.DEFAULT_PATH)


if __name__ == "__main__":
    unittest.main()
