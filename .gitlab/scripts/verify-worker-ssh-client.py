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
    return found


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
