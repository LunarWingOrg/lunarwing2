#!/usr/bin/env python3
"""WI#1097 acceptance item 3: prove the built-image ssh gate can actually fail.

Every socket-enabled lane ships an ssh client today, so `worker-<lane>-ssh-probe`
has only ever gone green on a real image. A gate never observed to fail is not
yet a gate: it certifies the exact hole it was added to close. Acceptance item 3
— "adding a worker to the socket matrix without an ssh client fails CI" — is the
one box no pipeline has demonstrated, because no such lane exists.

This script is the deliberate negative control. It takes the candidate's REAL
exported rootfs — the very tar the probe job reads — removes what makes the lane
usable, and requires the production probe to refuse the result. Three properties
make that a real control rather than a restatement of the unit tests:

* **The image is the real one.** The tar is the candidate's own exported
  filesystem with its real layout, real loader configuration and real PATH;
  only the client (or its loader dependencies) is taken away. A synthetic
  fixture proves the parser, not the gate.
* **The probe is the real one.** The check runs the production probe's own
  `check_archive` over the derived archive — the decision path the probe job
  takes — so a probe that stopped discriminating fails this job.
* **The lane is derived, not named.** The lane is checked against
  `worker_ssh_agent_lanes`, the same helper the socket mount site and the
  tenant-build smoke gate call, so the control only ever proves a lane that
  genuinely receives `SSH_AUTH_SOCK`.

Two clientless shapes are exercised, because they fail at different points and
only the second one is caught by the usability half of the probe:

1. **no client at all** — the #1089 shape. Nothing on the image's PATH resolves
   to an executable `ssh`; the probe must refuse for absence.
2. **a client that cannot start** — `ssh` is still present, mode-0755 and on
   PATH, but the ELF interpreter and every `DT_NEEDED` library it names are
   gone. The kernel reports the *binary's* path when that fails at fork, so an
   operator reads `cannot run ssh: No such file or directory` on a lane every
   presence gate passed. Only the usability half of the probe catches this, so
   this shape proves the gate would go red on a lane that ships a broken client.

Each shape is first verified to still describe what it claims (shape 2 must
still resolve a client through the image's PATH), then the probe must refuse it.
The archive rewrite is a real filesystem operation, not a string edit: entries
are dropped by name and the archive is rebuilt, so the derived tar is one the
probe parses exactly as it parses the candidate's. A refusal is the expected
result; a pass means the gate cannot fail, and this job fails loudly on it.
"""

from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
import os
import pathlib
import subprocess
import sys
import tarfile
import tempfile

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
BUILD_LIB = REPO_ROOT / "ic/scripts/mt-admin-lib/05-tenant-build.sh"
PROBE_SCRIPT = REPO_ROOT / ".gitlab/scripts/verify-worker-ssh-client.py"
PROBE_NAME = "ssh"

sys.dont_write_bytecode = True
sys.path.insert(0, str(REPO_ROOT / ".gitlab/scripts"))
from worker_candidate_config import fetch_candidate_config  # noqa: E402


def die(message: str) -> None:
    print(f"ERROR: {message}", file=sys.stderr)
    raise SystemExit(1)


def load_probe():
    """The production probe module, loaded from its real path.

    Importing the shipped script rather than reimplementing the decision is the
    point: this control must exercise the code the probe job runs, so that a
    probe which stopped refusing a clientless export fails this job.
    """
    spec = importlib.util.spec_from_file_location("verify_worker_ssh_client", PROBE_SCRIPT)
    if spec is None or spec.loader is None:
        die(f"cannot load the production probe at {PROBE_SCRIPT}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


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


def client_names(probe, members: dict[str, tarfile.TarInfo], path_value: str) -> list[str]:
    """Every exported name that could satisfy `command -v ssh`.

    Not only the name the probe resolves first: an image may carry several
    candidates (a distro client plus a wrapper), and leaving one behind would
    make the control vacuously green while the lane still ships a client. Both
    the resolved target and the PATH entry's own name are collected, so a
    symlinked client is removed along with what it points at.
    """
    names: list[str] = []
    for directory in path_value.split(":"):
        if not directory.startswith("/"):
            die(f"image PATH carries a non-canonical directory {directory!r}")
        candidate = normalize(f"{directory.rstrip('/')}/{PROBE_NAME}")
        resolved = probe.resolve_path(f"{directory.rstrip('/')}/{PROBE_NAME}", members)
        if resolved is None or not probe.is_executable(members.get(resolved)):
            continue
        for name in (resolved, candidate):
            if name in members and name not in names:
                names.append(name)
    return names


def dependency_names(probe, archive: pathlib.Path, members: dict[str, tarfile.TarInfo],
                     clients: list[str]) -> list[str]:
    """The interpreter and shared libraries the clients name, as exported names.

    Read through the probe's own ELF parser and resolver, so the set removed
    here is exactly the set the probe looks for. A name that does not resolve
    to an exported entry is skipped: it is already absent, and inventing it
    would be wrong.
    """
    names: list[str] = []
    for client in clients:
        elf = probe.parse_elf(probe.read_member_bytes(members, archive, client))
        if elf is None:
            continue
        interp = elf.get("interp") or ""
        candidates = [interp] if interp else []
        directories = probe.library_search_dirs(
            elf.get("runpaths") or [], probe.loader_config_dirs(members, archive)
        )
        for library in elf.get("needed") or []:
            if not library:
                continue
            candidates.extend(f"{directory.rstrip('/')}/{library}" for directory in directories)
        for candidate in candidates:
            resolved = probe.resolve_path(candidate, members)
            if resolved is not None and resolved in members and resolved not in names:
                names.append(resolved)
    return names


def write_without(archive: pathlib.Path, destination: pathlib.Path,
                  removed: set[str]) -> int:
    """Rebuild the export with `removed` entries dropped; return entries kept.

    Regular files are copied through, everything else (directories, symlinks,
    hard links, devices) is re-added as the header it already is — a hard link
    carries no data of its own, so re-adding the header is exactly what the
    candidate export held.
    """
    kept = 0
    with tarfile.open(archive, "r:*") as source, tarfile.open(destination, "w") as target:
        for member in source:
            if normalize(member.name) in removed:
                continue
            extracted = source.extractfile(member) if member.isreg() else None
            target.addfile(member, extracted)
            kept += 1
    return kept


def expect_refusal(probe, archive: pathlib.Path, path_value: str, lane: str,
                   shape: str, fragment: str) -> None:
    """Run the production probe over the derived archive; require a refusal.

    The refusal must also name the reason the shape was built for. Without that
    check the unusable-client shape would pass on an absence refusal, so the
    control would claim to prove the usability half of the gate while only ever
    exercising the presence half.

    A pass here is the finding this job exists to surface: the gate accepted a
    clientless export for a lane that receives SSH_AUTH_SOCK.
    """
    print(f"negative control [{shape}]: probing the derived export for lane {lane}")
    captured = io.StringIO()
    try:
        with contextlib.redirect_stderr(captured):
            found = probe.check_archive(archive, path_value)
    except SystemExit as refusal:
        if refusal.code in (0, None):
            die(
                f"the ssh probe exited {refusal.code} on a clientless export; "
                "a zero status is not a refusal"
            )
        reason = captured.getvalue()
        if fragment not in reason:
            die(
                f"the probe refused the {shape} export, but not for the reason that "
                f"shape exists to prove: expected {fragment!r} in its message, got "
                f"{reason.strip()!r}. A control that passes on the wrong refusal "
                "proves nothing (WI#1097)"
            )
        # Echo the probe's own words: a passing control must leave the refusal it
        # observed in the job trace, so the evidence is readable without rerunning
        # anything.
        print(f"negative control [{shape}] PASSED: the probe refused the derived export")
        for line in reason.strip().splitlines():
            print(f"  probe: {line}")
        return
    die(
        f"NEGATIVE CONTROL FAILED [{shape}]: the built-image ssh probe accepted "
        f"{found} on a clientless export of a lane that receives SSH_AUTH_SOCK. "
        "The gate cannot fail, so it certifies the hole it exists to close "
        "(WI#1097 acceptance item 3)."
    )


def run_negative_control(probe, archive: pathlib.Path, path_value: str, lane: str) -> None:
    if not archive.is_file() or archive.stat().st_size == 0:
        die(f"rootfs export {archive} is missing or empty")
    members = probe.load_members(archive)
    # Control: the shipped export must satisfy the probe before anything is
    # removed. Without this the job could go green because the rewrite broke the
    # archive, or because the lane never shipped a client and the real probe job
    # should already have failed.
    try:
        shipped = probe.check_archive(archive, path_value)
    except SystemExit:
        die(
            f"the shipped export {archive} does not satisfy the ssh probe; the "
            "negative control cannot prove a refusal the real probe job has not "
            "already reported"
        )
    print(f"control: the shipped export satisfies the probe ({shipped})")

    clients = client_names(probe, members, path_value)
    if not clients:
        die(
            "no exported name resolves to an executable ssh, yet the probe passed; "
            "the probe and this control disagree about the same archive"
        )
    dependencies = dependency_names(probe, archive, members, clients)
    if not dependencies:
        die(
            f"the shipped client {clients} names no resolvable ELF interpreter or "
            "DT_NEEDED library, so the unusable-client shape would remove nothing "
            "and prove nothing (WI#1097)"
        )

    with tempfile.TemporaryDirectory(prefix="ssh-negative-control-") as temporary:
        root = pathlib.Path(temporary)
        absent = root / "no-client.tar"
        kept = write_without(archive, absent, set(clients))
        print(f"derived a clientless export: removed {len(clients)} client(s), kept {kept} entries")
        expect_refusal(probe, absent, path_value, lane, "no client", "carries no executable ssh")
        absent.unlink()

        unusable = root / "unusable-client.tar"
        kept = write_without(archive, unusable, set(dependencies))
        print(
            f"derived an unusable-client export: removed {len(dependencies)} loader "
            f"dependency(ies), kept {kept} entries"
        )
        # The shape only proves the usability half if a client is still there to
        # be started; otherwise the refusal below would just be the absence one.
        still_resolves = probe.find_probe(probe.load_members(unusable), path_value)
        if still_resolves is None:
            die(
                "the unusable-client shape removed so much that no executable ssh "
                "resolves any more; it would prove the absence refusal twice "
                "instead of the usability one (WI#1097)"
            )
        print(f"the derived export still resolves {still_resolves}, but cannot start it")
        expect_refusal(probe, unusable, path_value, lane, "unusable client", "cannot run")
        unusable.unlink()

    print(
        f"ssh negative control PASSED for lane {lane}: the built-image probe refuses a "
        "clientless export of a lane that receives SSH_AUTH_SOCK (WI#1097 acceptance item 3)"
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
    probe = load_probe()
    enabled = socket_lanes()
    if args.lane not in enabled:
        die(
            f"lane {args.lane} does not receive SSH_AUTH_SOCK (allowlist: "
            f"{', '.join(enabled)}); a negative control on it would prove nothing, "
            "because the probe skips that lane by design (WI#1097)"
        )
    if args.path is not None:
        path_value = args.path
    else:
        image_ref = os.environ.get("WORKER_IMAGE_REF", "")
        image_digest = os.environ.get("WORKER_IMAGE_DIGEST", "")
        if not image_ref or not image_digest:
            die("WORKER_IMAGE_REF and WORKER_IMAGE_DIGEST are required")
        path_value = probe.path_from_config(fetch_candidate_config(image_ref, image_digest))
    run_negative_control(probe, args.archive, path_value, args.lane)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
