#!/usr/bin/env python3
"""Offline inventory for the OMEMO independent-client harness (G2/G7).

Run the transcript fixtures, inspect a candidate client file, list tools on
PATH and search the vendored Rust sources for text. No device or server is
contacted. An operator must verify the build, device, server and session
compatibility separately (docs/ops/OMEMO_PQ_INTEROP_RUNBOOK.md).

An evaluated inventory exits 2 (exchange blocked, live prerequisites
unverified). A failed fixture or unevaluable check exits 1. The offline
inventory cannot certify readiness or report an exchange.
"""

from __future__ import annotations

import argparse
import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys

# The pin, as docs/plans/OMEMO_PQ_EXTENSION_PLAN.md records it. A different pin
# is a different compatibility claim, so it is a constant rather than an option.
CLIENT_NAME = "monocles chat"
CLIENT_VERSION = "v2.3.2"
CLIENT_COMMIT = "f2bfba88dbf229b6d65f490d9aba8c7a41efe590"
FDROID_VERSION_CODE = "20804"
SESSION_FORK = "monocles/pq-omemo-2"
PROTO_XEP_REVISION = "0.0.16"

TRANSCRIPT_VERIFIER = "verify-omemo-pq-transcripts.py"

# Substrings can also occur in comments, examples and disabled code.
SESSION_TERMS = ("pqxdh", "ml-kem", "mlkem", "kyber", "ml-dsa", "mldsa", "spqr")
SERVER_TOOLS = ("prosodyctl", "ejabberdctl", "podman", "docker")

# The FFI symbol family each capability of the peer's §4.3 bundle would need,
# and the interface its absence denies LunarWing. Matching text in the C ABI
# bindings shows only that a symbol family exists locally; it never shows that
# LunarWing produces or consumes the pinned bundle.
BUNDLE_INTERFACES = (
    (
        "pqxdh key agreement",
        ("pqxdh",),
        "a session-establishment entry point that runs X3DH with a KEM",
    ),
    (
        "kem encapsulation",
        ("kem",),
        "a KEM public key on the bundle and its ciphertext on the handshake",
    ),
    (
        "ml-kem key material",
        ("ml_kem", "mlkem", "kyber"),
        "ML-KEM key generation, encapsulation and decapsulation",
    ),
    (
        "ml-dsa signatures",
        ("ml_dsa", "mldsa", "dilithium"),
        "the FIPS 204 signature over the §4.9.1 identity transcript",
    ),
    (
        "post-quantum ratchet",
        ("spqr",),
        "a post-quantum ratchet step beside the Double Ratchet",
    ),
    (
        "hybrid identity",
        ("hybrid",),
        "one identity that carries both a classical and a post-quantum key",
    ),
)

# The bundle fields a peer must read, which the classical accessors below
# cannot express.
REQUIRED_BUNDLE_FIELDS = ("kem_pk", "pq_sig", "ik_sig")

FAILED = "failed"


class Report:
    """Collects one line per check, grouped by the claim it supports."""

    def __init__(self) -> None:
        self.rows: list[tuple[str, str, str, str]] = []

    def add(self, group: str, name: str, status: str, detail: str) -> None:
        self.rows.append((group, name, status, detail))

    def failed(self) -> bool:
        return any(status == FAILED for _, _, status, _ in self.rows)

    def render(self) -> str:
        width = max((len(row[1]) for row in self.rows), default=0)
        lines = []
        group = None
        for row_group, name, status, detail in self.rows:
            if row_group != group:
                group = row_group
                lines.append(f"\n{group}")
            lines.append(f"  {status:<10} {name:<{width}}  {detail}")
        return "\n".join(lines)


def check_fixtures(report: Report, scripts_dir: pathlib.Path) -> None:
    """Run the standalone transcript verifier and record its result."""
    verifier = scripts_dir / TRANSCRIPT_VERIFIER
    if not verifier.is_file():
        report.add(
            "1. Fixtures",
            TRANSCRIPT_VERIFIER,
            FAILED,
            f"verifier not found at {verifier}",
        )
        return
    try:
        result = subprocess.run(
            [sys.executable, str(verifier)], capture_output=True, check=False
        )
    except OSError as error:
        report.add("1. Fixtures", TRANSCRIPT_VERIFIER, FAILED, str(error))
        return
    matched = result.returncode == 0
    report.add(
        "1. Fixtures",
        "transcript vectors",
        "ok" if matched else FAILED,
        "all three published vectors reproduce"
        if matched
        else f"verifier exited {result.returncode}",
    )
    report.add(
        "1. Fixtures",
        "scope",
        "info",
        "embedded vectors only; no LunarWing session code or peer involved",
    )


def client_file_status(path: pathlib.Path | None) -> tuple[str, str]:
    if path is None:
        return "missing", "no --client-path supplied"
    try:
        metadata = path.stat()
    except (FileNotFoundError, NotADirectoryError):
        return "missing", "client path does not exist"
    except OSError as error:
        return FAILED, f"cannot inspect client file: {error.strerror}"
    if not stat.S_ISREG(metadata.st_mode) or metadata.st_size == 0:
        return "invalid", "expected a nonempty regular file"
    return "present", "nonempty regular file; build identity unverified"


def check_peer(report: Report, client_path: pathlib.Path | None) -> None:
    """Inspect local files without launching the client or any server tool."""
    group = "2. Local peer inputs"
    report.add(
        group,
        "expected client",
        "info",
        f"{CLIENT_NAME} {CLIENT_VERSION} ({CLIENT_COMMIT[:9]}), "
        f"F-Droid {FDROID_VERSION_CODE}, proto-XEP {PROTO_XEP_REVISION}",
    )
    report.add(group, "client file", *client_file_status(client_path))
    present = [tool for tool in SERVER_TOOLS if shutil.which(tool)]
    report.add(
        group,
        "server tools on PATH",
        "present" if present else "missing",
        ", ".join(present) if present else f"none of {', '.join(SERVER_TOOLS)}",
    )
    report.add(group, "device authorization", "unverified", "no device or emulator contacted")
    report.add(group, "disposable XMPP server", "unverified", "no server contacted")


def raise_walk_error(error: OSError) -> None:
    # A partial scan cannot establish that a term is absent.
    raise error


def check_session_stack(report: Report, source_root: pathlib.Path) -> None:
    """Inventory text independently of session compatibility."""
    group = "3. Vendored session sources"
    vendored = source_root.parent / "vendor" / "libsignal-protocol"
    found: set[str] = set()
    scanned = 0
    try:
        for directory, _, files in os.walk(vendored, onerror=raise_walk_error):
            for name in files:
                if not name.endswith(".rs"):
                    continue
                path = pathlib.Path(directory) / name
                if not path.is_file():
                    raise OSError(f"expected a regular source file at {path}")
                text = path.read_text(encoding="utf-8").lower()
                scanned += 1
                found.update(term for term in SESSION_TERMS if term in text)
    except (OSError, UnicodeError) as error:
        report.add(group, "vendor scan", FAILED, str(error))
    else:
        if scanned:
            matches = ", ".join(sorted(found)) or "none"
            report.add(group, "vendor text matches", "info", f"{matches} ({scanned} Rust files)")
        else:
            report.add(group, "vendor scan", FAILED, f"no Rust files in {vendored}")
    report.add(
        group,
        f"{SESSION_FORK} compatibility",
        "unverified",
        "requires evidence of both producing and consuming the peer's §4.3 bundle",
    )


def check_bundle_interfaces(report: Report, source_root: pathlib.Path) -> None:
    """Name the session interfaces the pinned bundle needs and the tree lacks.

    Reads the vendored C ABI bindings only. An absent capability is reported
    as the interface it denies; a present one is still unverified, because
    text in a binding proves nothing about producing or consuming a bundle.
    """
    group = "4. Session interface gap"
    bindings = (
        source_root.parent / "vendor" / "libsignal-protocol-sys" / "bindings.rs"
    )
    try:
        text = bindings.read_text(encoding="utf-8").lower()
    except (OSError, UnicodeError) as error:
        report.add(
            group,
            "ffi bindings",
            "unverified",
            f"interface gap not evaluated: {error}",
        )
        return

    for name, terms, interface in BUNDLE_INTERFACES:
        if any(term in text for term in terms):
            report.add(group, name, "present", "symbol family found; behaviour unverified")
        else:
            report.add(group, name, "absent", f"cannot provide {interface}")

    accessors = sorted(set(re.findall(r"session_pre_key_bundle_get_(\w+)", text)))
    report.add(
        group,
        "bundle accessors",
        "info",
        ", ".join(accessors) if accessors else "none observed in the bindings",
    )
    denied = [field for field in REQUIRED_BUNDLE_FIELDS if field not in accessors]
    report.add(
        group,
        "bundle fields",
        "absent" if denied else "present",
        f"no accessor for {', '.join(denied)}" if denied else "all fields exposed",
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--source-root",
        type=pathlib.Path,
        default=pathlib.Path(__file__).resolve().parents[1] / "src",
        help="LunarWing source root (default: this script's ../src)",
    )
    parser.add_argument(
        "--client-path",
        type=pathlib.Path,
        default=None,
        help="candidate APK or desktop build; only file type and size are checked",
    )
    args = parser.parse_args()

    scripts_dir = pathlib.Path(__file__).resolve().parent
    report = Report()
    check_fixtures(report, scripts_dir)
    check_peer(report, args.client_path)
    check_session_stack(report, args.source_root)
    check_bundle_interfaces(report, args.source_root)

    print(f"OMEMO post-quantum interop preflight — {CLIENT_NAME} {CLIENT_VERSION}")
    print(report.render())

    print()
    if report.failed():
        print("FAILED: a local check failed; no exchange attempted.")
        return 1
    print("BLOCKED: live prerequisites and session compatibility unverified; no exchange attempted.")
    print("See docs/ops/OMEMO_PQ_INTEROP_RUNBOOK.md for independent verification.")
    return 2


if __name__ == "__main__":
    sys.exit(main())
