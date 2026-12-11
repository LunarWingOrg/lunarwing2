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
import struct
import tarfile
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
PROBE = ROOT / ".gitlab/scripts/verify-worker-ssh-client.py"
PATH_VALUE = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
INTERP = "/lib64/ld-linux-x86-64.so.2"


def load_probe():
    spec = importlib.util.spec_from_file_location("verify_worker_ssh_client", PROBE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def build_elf(interp: str = INTERP, needed: tuple[str, ...] = ("libc.so.6",),
              runpath: str = "") -> bytes:
    """A minimal but real 64-bit ELF executable: PT_INTERP plus a PT_DYNAMIC.

    The probe now decides usability by parsing the client's ELF headers, so a
    four-byte `xxxx` fixture no longer describes a client that could run. This
    builds the smallest object the parser accepts — one program header table
    with an interpreter segment and a dynamic segment whose DT_NEEDED entries
    index into a .dynstr — so the fixtures below are what they claim to be.
    """
    strings = b""
    offsets: dict[str, int] = {}

    def intern(value: str) -> int:
        nonlocal strings
        if value not in offsets:
            offsets[value] = len(strings)
            strings += value.encode() + b"\x00"
        return offsets[value]

    entries = [(1, intern(name)) for name in needed]
    if runpath:
        entries.append((29, intern(runpath)))
    entries.append((0, 0))
    dynamic = b"".join(struct.pack("<QQ", tag, value) for tag, value in entries)

    interp_bytes = interp.encode() + b"\x00"
    ehsize, phentsize, shentsize = 64, 56, 64
    phnum, shnum = 2, 4
    phoff = ehsize
    interp_off = phoff + phnum * phentsize
    dynamic_off = interp_off + len(interp_bytes)
    dynstr_off = dynamic_off + len(dynamic)
    shstr_off = dynstr_off + len(strings)

    # Section names: index 0 is the null name, then ".dynamic", ".dynstr",
    # ".shstrtab" — the probe finds .dynstr through the .dynamic section's
    # sh_link, so the fixture must carry a real SHT_DYNAMIC section header.
    shstr = b"\x00.dynamic\x00.dynstr\x00.shstrtab\x00"
    dynamic_name = 1
    dynstr_name = len(b"\x00.dynamic\x00")
    shstr_name = len(b"\x00.dynamic\x00.dynstr\x00")
    shstr_index = shnum - 1

    shoff = shstr_off + len(shstr)
    header = bytearray(ehsize)
    header[0:4] = b"\x7fELF"
    header[4] = 2          # ELFCLASS64
    header[5] = 1          # ELFDATA2LSB
    header[6] = 1          # EV_CURRENT
    # e_type, e_machine, e_version, e_entry, e_phoff, e_shoff, e_flags,
    # e_ehsize, e_phentsize, e_phnum, e_shentsize, e_shnum, e_shstrndx
    struct.pack_into("<HHIQQQIHHHHHH", header, 0x10,
                     2, 62, 1, 0, phoff, shoff, 0,
                     ehsize, phentsize, phnum, shentsize, shnum, shstr_index)

    def program_header(p_type: int, offset: int, size: int) -> bytes:
        return struct.pack("<IIQQQQQQ", p_type, 4, offset, offset, offset, size, size, 1)

    def section_header(name: int, sh_type: int, offset: int, size: int, link: int) -> bytes:
        return struct.pack("<IIQQQQIIQQ", name, sh_type, 0, 0, offset, size, link, 0, 1, 0)

    # (name, sh_type, offset, size, sh_link): the .dynamic section points at
    # .dynstr (index 2) so DT_NEEDED offsets resolve back to library names.
    layout = (
        (0, 0, 0, 0, 0),
        (dynamic_name, 6, dynamic_off, len(dynamic), 2),
        (dynstr_name, 3, dynstr_off, len(strings), 0),
        (shstr_name, 3, shstr_off, len(shstr), 0),
    )
    sections = b"".join(section_header(*entry) for entry in layout)

    return bytes(header) + program_header(3, interp_off, len(interp_bytes)) + \
        program_header(2, dynamic_off, len(dynamic)) + interp_bytes + dynamic + \
        strings + shstr + sections


def write_tar(path: pathlib.Path, entries: dict[str, tuple]) -> None:
    """entries: name -> ("file", mode, data) | ("dir", mode) | ("link", target)
    | ("hardlink", target)."""
    with tarfile.open(path, "w") as tar:
        for name, (kind, value, *rest) in entries.items():
            member = tarfile.TarInfo(name)
            member.uid = member.gid = 0
            if kind == "dir":
                member.type = tarfile.DIRTYPE
                member.mode = value
                tar.addfile(member)
            elif kind == "file":
                member.type = tarfile.REGTYPE
                member.mode = value
                data = rest[0] if rest else build_elf()
                member.size = len(data)
                tar.addfile(member, io.BytesIO(data))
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
            "lib64": ("dir", 0o755),
            "lib64/ld-linux-x86-64.so.2": ("file", 0o755),
            "lib": ("dir", 0o755),
            "lib/libc.so.6": ("file", 0o755),
        }
        # The interpreter and libraries the default fixture's client names.
        # Fixtures that build their own layout spread this in so they describe
        # a client that can actually be started, not just one that is present.
        self.runtime = {
            "lib64": ("dir", 0o755),
            "lib64/ld-linux-x86-64.so.2": ("file", 0o755),
            "lib": ("dir", 0o755),
            "lib/libc.so.6": ("file", 0o755),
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
            **self.runtime,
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
            **self.runtime,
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
            **self.runtime,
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
            **self.runtime,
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


class UnusableClientTests(unittest.TestCase):
    """WI#1097: a client that is present, executable and on PATH is not yet a
    usable one.

    Acceptance item 1 asks for a *usable* ssh client, and every gate that
    shipped before this one stopped at presence. A binary whose ELF interpreter
    or DT_NEEDED libraries are missing from the runtime export fails at fork
    exactly as a missing binary does — and the kernel names the *binary* in
    that error, so the operator reads `cannot run ssh: No such file or
    directory` and diagnoses a network or key problem, which is the #1089
    symptom on a lane every presence gate passed. These are the negative
    controls for that half: each one must be refused.
    """

    def setUp(self):
        self.module = load_probe()
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = pathlib.Path(self.temporary.name)

    def export(self, client: bytes, extra: dict[str, tuple] | None = None) -> pathlib.Path:
        entries = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/bin/ssh": ("file", 0o755, client),
            "lib64": ("dir", 0o755),
            "lib64/ld-linux-x86-64.so.2": ("file", 0o755, b"\x7fELF loader"),
            "lib": ("dir", 0o755),
            "lib/libc.so.6": ("file", 0o755, b"\x7fELF libc"),
        }
        entries.update(extra or {})
        path = self.root / "rootfs.tar"
        write_tar(path, entries)
        return path

    def assert_refused(self, archive: pathlib.Path, fragment: str) -> None:
        with contextlib.redirect_stderr(io.StringIO()) as stderr, \
                self.assertRaises(SystemExit) as caught:
            self.module.check_archive(archive, PATH_VALUE)
        self.assertEqual(caught.exception.code, 1)
        self.assertIn(fragment, stderr.getvalue())

    def test_complete_client_passes(self):
        # The control: interpreter and every needed library are in the export,
        # so the probe must still pass. Without this the refusals below could
        # be an always-fail gate rather than a discriminating one.
        archive = self.export(build_elf(needed=("libc.so.6",)))
        self.assertEqual(self.module.check_archive(archive, PATH_VALUE), "/usr/bin/ssh")

    def test_missing_interpreter_is_refused(self):
        # `ssh` resolves and is mode-0755, but the loader the kernel must
        # exec first is absent: fork fails with ENOENT naming /usr/bin/ssh.
        entries = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/bin/ssh": ("file", 0o755, build_elf()),
            "lib": ("dir", 0o755),
            "lib/libc.so.6": ("file", 0o755, b"\x7fELF libc"),
        }
        path = self.root / "rootfs.tar"
        write_tar(path, entries)
        self.assert_refused(path, "ELF interpreter /lib64/ld-linux-x86-64.so.2")

    def test_missing_shared_library_is_refused(self):
        # The interpreter is present but a DT_NEEDED library is not — the
        # loader exits before main, and ssh never starts.
        archive = self.export(build_elf(needed=("libc.so.6", "libcrypto.so.4")))
        self.assert_refused(archive, "shared library libcrypto.so.4")

    def test_library_only_on_the_image_path_is_not_enough(self):
        # A library sitting in a PATH directory the loader does not search is
        # not a usable dependency; this pins that the probe consults the
        # loader's search path rather than the image PATH.
        archive = self.export(
            build_elf(needed=("libcrypto.so.4",)),
            extra={"usr/bin/libcrypto.so.4": ("file", 0o755, b"\x7fELF crypto")},
        )
        self.assert_refused(archive, "shared library libcrypto.so.4")

    def test_runpath_library_resolves(self):
        # The mirror of the above: a library the binary's own DT_RUNPATH
        # reaches IS usable, so a lane shipping it must still pass.
        archive = self.export(
            build_elf(needed=("libcrypto.so.4",), runpath="/opt/lib"),
            extra={
                "opt": ("dir", 0o755),
                "opt/lib": ("dir", 0o755),
                "opt/lib/libcrypto.so.4": ("file", 0o755, b"\x7fELF crypto"),
            },
        )
        self.assertEqual(self.module.check_archive(archive, PATH_VALUE), "/usr/bin/ssh")

    def test_symlinked_library_resolves(self):
        # Distro images routinely reach libc through a symlink chain; the probe
        # must resolve it the way the loader does rather than demand a file.
        archive = self.export(
            build_elf(needed=("libc.so.6",)),
            extra={
                "lib/libc.so.6": ("link", "libc-2.36.so"),
                "lib/libc-2.36.so": ("file", 0o755, b"\x7fELF libc"),
            },
        )
        self.assertEqual(self.module.check_archive(archive, PATH_VALUE), "/usr/bin/ssh")

    def test_wrapper_script_masquerading_as_ssh_is_refused(self):
        # A shell wrapper is not an ssh client the probe can vouch for: it
        # cannot see what the script execs. Refusing is the safe direction —
        # a lane that receives the socket must ship a real client.
        archive = self.export(b"#!/bin/sh\nexec /opt/real-ssh \"$@\"\n")
        self.assert_refused(archive, "not a dynamically linked ELF executable")

    def test_truncated_elf_is_refused(self):
        # A partially copied client must not pass on its magic bytes alone.
        archive = self.export(build_elf()[:32])
        self.assert_refused(archive, "not a dynamically linked ELF executable")

    def test_hardlinked_client_is_parsed_through_its_target(self):
        # A package that hardlinks ssh into /usr/bin ships a usable binary;
        # the probe must follow the link to read the ELF rather than see an
        # empty entry and refuse a lane that is in fact fine.
        entries = {
            "usr": ("dir", 0o755),
            "usr/bin": ("dir", 0o755),
            "usr/libexec": ("dir", 0o755),
            "usr/libexec/ssh": ("file", 0o755, build_elf()),
            "usr/bin/ssh": ("hardlink", "usr/libexec/ssh"),
            "lib64": ("dir", 0o755),
            "lib64/ld-linux-x86-64.so.2": ("file", 0o755, b"\x7fELF loader"),
            "lib": ("dir", 0o755),
            "lib/libc.so.6": ("file", 0o755, b"\x7fELF libc"),
        }
        path = self.root / "rootfs.tar"
        write_tar(path, entries)
        self.assertEqual(self.module.check_archive(path, PATH_VALUE), "/usr/bin/ssh")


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
