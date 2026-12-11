#!/usr/bin/env python3
"""WI#1128: probe a BUILT worker image for an ssh client.

#1097 acceptance item 2 asks for a capability check against the image that
ships. Everything that existed before this script proved capability against a
PATH shim on the build host (.gitlab/tests/test_worker_ssh_agent_matrix.py) or
against the Dockerfile text (!3180), so a lane whose Dockerfile installs
`openssh-client` in a stage the runtime image never copies passed every gate
while shipping no client.

The candidate jobs have BuildKit only — no podman, no docker — so the probe
cannot run the image the way mt-admin's worker_ssh_client_smoke does at tenant
build time. It reads the candidate's exported rootfs tar instead (the same
export the WI#425 out-of-band verification consumes), resolves the image's own
PATH from its published config, and requires an executable `ssh` to be
reachable through that PATH. A client installed in a discarded stage is simply
absent from the exported filesystem, which is exactly the hole being closed.

WI#1097: presence is not usability. Acceptance item 1 asks for a *usable* ssh
client, and a binary that is present, mode-0755 and on PATH still fails at fork
when its ELF interpreter or any DT_NEEDED shared library is missing from the
runtime export — and the kernel names the *binary* in that error, so the
operator sees `cannot run ssh: No such file or directory`, the #1089 symptom,
on a lane every presence gate passed. The probe therefore also resolves the
client's interpreter and every needed library through the same exported
filesystem, and refuses a client that could not be started.

The lane set is NOT hardcoded: the lane under test is checked against
worker_ssh_agent_lanes in ic/scripts/mt-admin-lib/05-tenant-build.sh, the same
helper the socket mount site and the tenant-build smoke gate call. A lane that
does not receive SSH_AUTH_SOCK is not required to ship a client.
"""

from __future__ import annotations

import argparse
import os
import pathlib
import posixpath
import struct
import subprocess
import sys
import tarfile

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
BUILD_LIB = REPO_ROOT / "ic/scripts/mt-admin-lib/05-tenant-build.sh"
PROBE = "ssh"
# Used only when a caller supplies no image config (unit fixtures). CI always
# resolves PATH from the published image config, so this is the fallback for
# `--path` in tests, never a silent substitute for a failed config fetch.
DEFAULT_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
MAX_SYMLINK_HOPS = 40
# Where the dynamic loader searches for the shared libraries an executable
# names as DT_NEEDED, beyond the directories baked into its DT_RUNPATH. These
# are glibc's compiled-in trusted directories; the per-image configuration in
# /etc/ld.so.conf.d (Debian multiarch) is added on top of them below.
LOADER_SEARCH_PATH = ("/lib", "/usr/lib", "/lib64", "/usr/lib64",
                      "/usr/local/lib", "/usr/local/lib64")
LD_SO_CONF = "etc/ld.so.conf"
LD_SO_CONF_DIR = "etc/ld.so.conf.d"
# glibc's default configuration always ships; a multiarch image adds its
# triplet directories through /etc/ld.so.conf.d/*.conf. Anything else is an
# image-specific directory the loader would consult, so the probe reads it
# rather than assuming a layout.
MAX_LD_SO_CONF_BYTES = 64 * 1024
ELF_MAGIC = b"\x7fELF"
PT_INTERP = 3
PT_DYNAMIC = 2
DT_NEEDED = 1
DT_RUNPATH = 29
DT_RPATH = 15
SHT_DYNAMIC = 6
SHT_STRTAB = 3
# A client whose export is not an ELF executable at all (a wrapper script, or a
# stub the image drops in) is outside what this probe can judge by parsing; the
# images this gate covers ship the distro's dynamically linked openssh-client.
MAX_ELF_HEADER = 64

sys.dont_write_bytecode = True
sys.path.insert(0, str(REPO_ROOT / ".gitlab/scripts"))
from worker_candidate_config import fetch_candidate_config  # noqa: E402


def die(message: str) -> None:
    print(f"ERROR: {message}", file=sys.stderr)
    raise SystemExit(1)


def socket_lanes() -> list[str]:
    """The production allowlist, read from the mt-admin helper itself."""
    try:
        result = subprocess.run(
            ["bash", "-ec", '. "$1"; worker_ssh_agent_lanes', "bash", str(BUILD_LIB)],
            capture_output=True, text=True, check=False,
        )
    except OSError as error:
        die(f"cannot run bash to read worker_ssh_agent_lanes: {error}")
    if result.returncode != 0:
        die(f"worker_ssh_agent_lanes failed: {result.stderr.strip()}")
    return [lane for lane in result.stdout.splitlines() if lane.strip()]


def normalize(name: str) -> str:
    return name.lstrip("/").removeprefix("./").rstrip("/")


def load_members(archive: pathlib.Path) -> dict[str, tarfile.TarInfo]:
    """Map the exported filesystem, refusing anything that hides an entry.

    An unapplied whiteout would make the archive claim a path exists when a
    later layer deleted it; the WI#425 verifier refuses them for the same
    reason, and a probe that cannot trust the export must not pass.
    """
    if not archive.is_file() or archive.stat().st_size == 0:
        die(f"rootfs export {archive} is missing or empty")
    members: dict[str, tarfile.TarInfo] = {}
    try:
        with tarfile.open(archive, "r:*") as tar:
            for member in tar:
                name = normalize(member.name)
                if any(part.startswith(".wh.") for part in name.split("/")):
                    die(f"rootfs export carries an unapplied whiteout {member.name!r}")
                if name:
                    members.setdefault(name, member)
    except (tarfile.TarError, OSError) as error:
        die(f"cannot read rootfs export {archive}: {error}")
    if not members:
        die(f"rootfs export {archive} contains no entries")
    return members


def resolve_path(path: str, members: dict[str, tarfile.TarInfo]) -> str | None:
    """Resolve one absolute path through the export's symlinks, or None."""
    pending = [part for part in path.split("/") if part]
    resolved = ""
    for _ in range(MAX_SYMLINK_HOPS):
        if not pending:
            return resolved
        candidate = posixpath.join(resolved, pending.pop(0))
        member = members.get(candidate)
        if member is None or not member.issym():
            resolved = candidate
            continue
        base = "/" if member.linkname.startswith("/") else f"/{resolved}"
        target = posixpath.normpath(posixpath.join(base, member.linkname, *pending))
        if not target.startswith("/"):
            die(f"rootfs export path {path} resolves outside the image root")
        resolved = ""
        pending = [part for part in target.split("/") if part]
    die(f"rootfs export path {path} has too many symlink hops")
    return None


def is_executable(member: tarfile.TarInfo | None) -> bool:
    """`command -v ssh` resolves to a runnable file.

    Hard links count: a package that hardlinks its client into /usr/bin ships a
    perfectly usable binary, and BuildKit's tar exporter emits the later name
    as a LNKTYPE entry with its own mode bits. Symlinks were already resolved
    by resolve_path; only the final entry's kind and mode matter here.
    """
    if member is None or member.mode & 0o111 == 0:
        return False
    return member.isreg() or member.islnk()


def read_member_bytes(members: dict[str, tarfile.TarInfo], archive: pathlib.Path, name: str) -> bytes:
    """The raw bytes of one exported file, or empty when it cannot be read.

    A hard link carries no data of its own in the tar; the linked-to entry is
    what the image actually executes, so follow the link to its target and read
    that. Symlinks were already resolved by resolve_path, so only LNKTYPE
    entries need following here.
    """
    member = members.get(name)
    hops = 0
    while member is not None and member.islnk() and hops < MAX_SYMLINK_HOPS:
        member = members.get(normalize(member.linkname))
        hops += 1
    if member is None or not member.isreg():
        return b""
    try:
        with tarfile.open(archive, "r:*") as tar:
            extracted = tar.extractfile(member)
            return extracted.read() if extracted is not None else b""
    except (tarfile.TarError, OSError, KeyError):
        return b""


def parse_elf(data: bytes) -> dict | None:
    """The load-time facts this probe needs, or None when data is not ELF.

    Reads only what decides whether the kernel and loader can start the
    program: the PT_INTERP interpreter path, the DT_NEEDED library names, and
    the DT_RPATH/DT_RUNPATH search directories. Anything unparseable returns
    None and is treated by the caller as "not a dynamically linked client this
    probe can vouch for" rather than as a pass.
    """
    if len(data) < MAX_ELF_HEADER or data[:4] != ELF_MAGIC:
        return None
    try:
        is_64 = data[4] == 2
        little = data[5] == 1
        order = "<" if little else ">"
        if is_64:
            e_phoff, = struct.unpack_from(order + "Q", data, 0x20)
            e_phentsize, e_phnum = struct.unpack_from(order + "HH", data, 0x36)
            e_shoff, = struct.unpack_from(order + "Q", data, 0x28)
            e_shentsize, e_shnum = struct.unpack_from(order + "HH", data, 0x3A)
        else:
            e_phoff, = struct.unpack_from(order + "I", data, 0x1C)
            e_phentsize, e_phnum = struct.unpack_from(order + "HH", data, 0x2A)
            e_shoff, = struct.unpack_from(order + "I", data, 0x20)
            e_shentsize, e_shnum = struct.unpack_from(order + "HH", data, 0x2E)
    except struct.error:
        return None

    interp = ""
    dynamic = b""
    for index in range(e_phnum):
        base = e_phoff + index * e_phentsize
        try:
            p_type, = struct.unpack_from(order + "I", data, base)
            if is_64:
                p_offset, p_filesz = struct.unpack_from(order + "QQ", data, base + 0x08)
            else:
                p_offset, p_filesz = struct.unpack_from(order + "II", data, base + 0x04)
        except struct.error:
            return None
        if p_type == PT_INTERP:
            raw = data[p_offset:p_offset + p_filesz]
            interp = raw.split(b"\x00", 1)[0].decode("utf-8", "replace")
        elif p_type == PT_DYNAMIC:
            dynamic = data[p_offset:p_offset + p_filesz]

    strings = _elf_string_table(data, order, is_64, e_shoff, e_shentsize, e_shnum)
    needed: list[str] = []
    runpaths: list[str] = []
    entry_size = 16 if is_64 else 8
    for offset in range(0, len(dynamic) - entry_size + 1, entry_size):
        try:
            tag, value = struct.unpack_from(order + ("QQ" if is_64 else "II"), dynamic, offset)
        except struct.error:
            return None
        if tag == 0:
            break
        if tag == DT_NEEDED:
            needed.append(_elf_string(strings, value))
        elif tag in (DT_RPATH, DT_RUNPATH):
            runpaths.extend(part for part in _elf_string(strings, value).split(":") if part)
    return {"interp": interp, "needed": needed, "runpaths": runpaths}


def _elf_string(table: bytes, offset: int) -> str:
    if offset < 0 or offset >= len(table):
        return ""
    return table[offset:].split(b"\x00", 1)[0].decode("utf-8", "replace")


def _elf_string_table(data: bytes, order: str, is_64: bool,
                      e_shoff: int, e_shentsize: int, e_shnum: int) -> bytes:
    """The .dynstr contents, located through the section headers.

    DT_NEEDED and DT_RUNPATH hold offsets into .dynstr, so the probe needs the
    section table to turn those offsets back into names. A stripped export that
    carries no section headers yields an empty table, which makes every lookup
    empty — the caller then has no library names to satisfy and refuses.
    """
    if e_shoff == 0 or e_shnum == 0:
        return b""
    dynamic_index = -1
    for index in range(e_shnum):
        base = e_shoff + index * e_shentsize
        try:
            sh_type, = struct.unpack_from(order + "I", data, base + 0x04)
        except struct.error:
            return b""
        if sh_type == SHT_DYNAMIC:
            dynamic_index = index
    if dynamic_index < 0:
        return b""
    base = e_shoff + dynamic_index * e_shentsize
    try:
        link, = struct.unpack_from(order + "I", data, base + 0x28 if is_64 else base + 0x18)
        str_base = e_shoff + link * e_shentsize
        offset, size = struct.unpack_from(order + ("QQ" if is_64 else "II"),
                                          data, str_base + (0x18 if is_64 else 0x10))
    except struct.error:
        return b""
    if link >= e_shnum or size == 0:
        return b""
    return data[offset:offset + size]


def loader_config_dirs(members: dict[str, tarfile.TarInfo], archive: pathlib.Path) -> tuple[str, ...]:
    """Directories the image's own loader configuration adds to the search path.

    Debian and its derivatives place shared libraries in multiarch directories
    (`/usr/lib/x86_64-linux-gnu`) that glibc's compiled-in defaults do not
    name; the image declares them in /etc/ld.so.conf.d/*.conf. Assuming a
    fixed layout would refuse every real worker image, so the probe reads the
    export's own configuration instead of guessing.
    """
    directories: list[str] = []
    for name in _ld_so_conf_members(members):
        for line in _read_export_text(members, archive, name).splitlines():
            entry = line.split("#", 1)[0].strip()
            if not entry or not entry.startswith("/"):
                continue
            if entry not in directories:
                directories.append(entry)
    return tuple(directories)


def _ld_so_conf_members(members: dict[str, tarfile.TarInfo]) -> list[str]:
    names = [LD_SO_CONF] if LD_SO_CONF in members else []
    prefix = f"{LD_SO_CONF_DIR}/"
    names.extend(sorted(name for name in members if name.startswith(prefix) and name.endswith(".conf")))
    return names


def _read_export_text(members: dict[str, tarfile.TarInfo], archive: pathlib.Path, name: str) -> str:
    data = read_member_bytes(members, archive, name)[:MAX_LD_SO_CONF_BYTES]
    return data.decode("utf-8", "replace")


def library_search_dirs(runpaths: list[str], configured: tuple[str, ...] = ()) -> tuple[str, ...]:
    """Directories the loader will search, in the order it consults them."""
    return tuple(runpaths) + tuple(configured) + LOADER_SEARCH_PATH


def missing_load_dependencies(elf: dict, members: dict[str, tarfile.TarInfo],
                              archive: pathlib.Path | None = None) -> list[str]:
    """Names of the interpreter and shared libraries the export cannot satisfy.

    An executable that is present, mode-0755 and on PATH still fails at fork
    with `No such file or directory` when its ELF interpreter is absent or any
    DT_NEEDED library cannot be found — the kernel reports the *binary's* path
    in that error, so the operator sees a missing ssh rather than a missing
    library. That is the usability half of the #1097 acceptance wording, and it
    is invisible to a presence check.
    """
    missing: list[str] = []
    interp = elf.get("interp") or ""
    if interp and not _resolves_in_export(interp, members):
        missing.append(f"ELF interpreter {interp}")
    configured = loader_config_dirs(members, archive) if archive is not None else ()
    directories = library_search_dirs(elf.get("runpaths") or [], configured)
    for library in elf.get("needed") or []:
        if not library:
            continue
        if not any(_resolves_in_export(f"{directory.rstrip('/')}/{library}", members)
                   for directory in directories):
            missing.append(f"shared library {library}")
    return missing


def _resolves_in_export(path: str, members: dict[str, tarfile.TarInfo]) -> bool:
    resolved = resolve_path(path, members)
    return resolved is not None and members.get(resolved) is not None


def find_probe(members: dict[str, tarfile.TarInfo], path_value: str) -> str | None:
    """The `command -v ssh` decision, taken against the exported filesystem."""
    if not path_value:
        die("image PATH is empty; cannot resolve the ssh client")
    for directory in path_value.split(":"):
        if not directory.startswith("/"):
            die(f"image PATH carries a non-canonical directory {directory!r}")
        resolved = resolve_path(f"{directory.rstrip('/')}/{PROBE}", members)
        if resolved is not None and is_executable(members.get(resolved)):
            return f"/{resolved}"
    return None


def path_from_config(config: dict) -> str:
    section = config.get("config") if isinstance(config, dict) else None
    environment = section.get("Env") if isinstance(section, dict) else None
    for entry in environment or []:
        if isinstance(entry, str) and entry.startswith("PATH="):
            return entry.removeprefix("PATH=")
    return DEFAULT_PATH


def check_archive(archive: pathlib.Path, path_value: str) -> str:
    members = load_members(archive)
    found = find_probe(members, path_value)
    if found is None:
        die(
            f"built image {archive} carries no executable {PROBE} on PATH "
            f"({path_value}); this lane receives SSH_AUTH_SOCK, so its image "
            "must ship an ssh client (WI#1128)"
        )
    require_runnable_client(archive, members, found)
    return found


def require_runnable_client(archive: pathlib.Path,
                            members: dict[str, tarfile.TarInfo], found: str) -> None:
    """Refuse a client that is present and on PATH but cannot be started.

    #1097 acceptance item 1 asks for a *usable* ssh client, and the presence
    check above proves only that the path resolves to an executable file. A
    binary whose ELF interpreter or DT_NEEDED libraries are absent from the
    runtime export fails at fork exactly as a missing binary does, and the
    kernel names the binary in that error — so the operator sees `cannot run
    ssh: No such file or directory`, the #1089 symptom, on a lane every
    presence gate passed.
    """
    data = read_member_bytes(members, archive, found.lstrip("/"))
    elf = parse_elf(data)
    if elf is None:
        die(
            f"built image {archive} ships {found} on PATH, but it is not a "
            f"dynamically linked ELF executable this probe can vouch for; a "
            "lane receiving SSH_AUTH_SOCK must ship a runnable ssh client "
            "(WI#1097)"
        )
    missing = missing_load_dependencies(elf, members, archive)
    if missing:
        die(
            f"built image {archive} ships {found} on PATH, but it cannot run: "
            f"{', '.join(missing)} absent from the runtime export; this lane "
            "receives SSH_AUTH_SOCK, so its ssh client must be usable, not "
            "merely present (WI#1097)"
        )


def _argument_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lane", required=True)
    parser.add_argument("--archive", required=True, type=pathlib.Path)
    parser.add_argument(
        "--path", default=None,
        help="PATH to resolve against instead of the published image config",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = _argument_parser().parse_args(argv)
    enabled = socket_lanes()
    if args.lane not in enabled:
        print(
            f"lane {args.lane} does not receive SSH_AUTH_SOCK "
            f"(allowlist: {', '.join(enabled)}); no ssh client required (WI#1128)"
        )
        return 0
    if args.path is not None:
        path_value = args.path
    else:
        image_ref = os.environ.get("WORKER_IMAGE_REF", "")
        image_digest = os.environ.get("WORKER_IMAGE_DIGEST", "")
        if not image_ref or not image_digest:
            die("WORKER_IMAGE_REF and WORKER_IMAGE_DIGEST are required")
        path_value = path_from_config(fetch_candidate_config(image_ref, image_digest))
    found = check_archive(args.archive, path_value)
    print(
        f"built-image ssh probe PASSED for lane {args.lane}: {found} on PATH "
        f"{path_value} (WI#1128)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
