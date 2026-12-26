#!/usr/bin/env python3
"""Preflight for the OMEMO post-quantum independent-client harness (G2/G7).

This script does **not** run an exchange. It checks, one prerequisite at a
time, whether a live two-way exchange between LunarWing and the pinned
independent client is possible on this host, and reports the precise missing
prerequisite when it is not.

It reports three things separately, because they are three different claims:

1. **Fixtures** — whether the three published transcript vectors still
   reproduce (delegated to ``verify-omemo-pq-transcripts.py``).
2. **Peer availability** — whether the pinned client build and a disposable
   XMPP server are reachable from here.
3. **Session implementation** — whether LunarWing has a session stack that can
   produce and consume the peer's bundle. This is a *source* check, not a
   capability claim: it reports what the vendored library does and does not
   contain.

Fixtures and test doubles cannot discharge G2 or G7. An exchange result is
reported by the operator running the runbook; this script never reports one.

Exit codes:

* ``0`` — every prerequisite this script can check is present.
* ``2`` — blocked: at least one prerequisite is missing (the expected result
  today, and the honest one).
* ``1`` — a check failed in a way that is not a missing prerequisite (for
  example an unreadable source tree).

Standard library only.
"""

from __future__ import annotations

import argparse
import pathlib
import shutil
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

# Names a compatible session implementation would have to bring into the
# vendored session library. Their absence is what blocks G2.
REQUIRED_SESSION_SYMBOLS = ("pqxdh", "ml-kem", "mlkem", "kyber", "ml-dsa", "mldsa", "spqr")

# Optional host tools an operator needs for the disposable-server half of the
# runbook. A missing tool is a missing prerequisite, not a failure.
SERVER_TOOLS = ("prosodyctl", "ejabberdctl", "podman", "docker")

OK = "ok"
MISSING = "missing"
FAILED = "failed"


class Report:
    """Collects one line per check, grouped by the claim it supports."""

    def __init__(self) -> None:
        self.rows: list[tuple[str, str, str, str]] = []

    def add(self, group: str, name: str, status: str, detail: str) -> None:
        self.rows.append((group, name, status, detail))

    def blocked(self) -> list[tuple[str, str, str, str]]:
        return [row for row in self.rows if row[1] and row[2] == MISSING]

    def failed(self) -> list[tuple[str, str, str, str]]:
        return [row for row in self.rows if row[2] == FAILED]

    def render(self) -> str:
        width = max((len(row[1]) for row in self.rows), default=0)
        lines = []
        group = None
        for row_group, name, status, detail in self.rows:
            if row_group != group:
                group = row_group
                lines.append(f"\n{group}")
            lines.append(f"  {status:<8} {name:<{width}}  {detail}")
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
    result = subprocess.run(
        [sys.executable, str(verifier)],
        capture_output=True,
        text=True,
        check=False,
    )
    matched = result.returncode == 0
    report.add(
        "1. Fixtures",
        "transcript vectors",
        OK if matched else FAILED,
        "all three published vectors reproduce"
        if matched
        else f"verifier exited {result.returncode}; fixtures no longer match the pin",
    )
    report.add(
        "1. Fixtures",
        "gates G2/G7",
        MISSING,
        "matching fixtures exercise no LunarWing session code and contact no peer",
    )


def check_peer(report: Report, client_path: pathlib.Path | None) -> None:
    """Whether the pinned client build and a disposable server are available."""
    report.add(
        "2. Peer availability",
        "client pin",
        OK,
        f"{CLIENT_NAME} {CLIENT_VERSION} ({CLIENT_COMMIT[:9]}), "
        f"F-Droid {FDROID_VERSION_CODE}, proto-XEP {PROTO_XEP_REVISION}",
    )
    if client_path is None:
        report.add(
            "2. Peer availability",
            "authorized device/emulator",
            MISSING,
            "pass --client-path with the pinned APK or a desktop build of the same commit",
        )
    elif client_path.exists():
        report.add(
            "2. Peer availability",
            "authorized device/emulator",
            OK,
            f"pinned build found at {client_path}",
        )
    else:
        report.add(
            "2. Peer availability",
            "authorized device/emulator",
            MISSING,
            f"no pinned build at {client_path}",
        )

    present = [tool for tool in SERVER_TOOLS if shutil.which(tool)]
    report.add(
        "2. Peer availability",
        "disposable XMPP server",
        OK if present else MISSING,
        f"found {', '.join(present)}" if present else f"none of {', '.join(SERVER_TOOLS)} on PATH",
    )


def check_session_stack(report: Report, source_root: pathlib.Path) -> None:
    """Report what the vendored session library does and does not contain."""
    vendored = source_root.parent / "vendor" / "libsignal-protocol"
    if not vendored.is_dir():
        report.add(
            "3. Session implementation",
            "vendored session library",
            FAILED,
            f"expected a vendored library at {vendored}",
        )
        return

    found: set[str] = set()
    for path in vendored.rglob("*.rs"):
        try:
            text = path.read_text(encoding="utf-8", errors="ignore").lower()
        except OSError:
            continue
        for symbol in REQUIRED_SESSION_SYMBOLS:
            if symbol in text:
                found.add(symbol)

    report.add(
        "3. Session implementation",
        f"{SESSION_FORK} compatibility",
        MISSING,
        "the pinned client uses a libsignal fork with PQXDH, ML-KEM, SPQR and a "
        "hybrid identity; LunarWing's vendored library has none of them",
    )
    report.add(
        "3. Session implementation",
        "post-quantum symbols in vendor",
        MISSING,
        "found: " + (", ".join(sorted(found)) if found else "none of " + ", ".join(REQUIRED_SESSION_SYMBOLS)),
    )
    report.add(
        "3. Session implementation",
        "bundle production/consumption",
        MISSING,
        "LunarWing can neither produce the §4.3 bundle nor consume one, so no "
        "exchange can be attempted",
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
        help="path to the pinned client build (APK or desktop build of the same commit)",
    )
    args = parser.parse_args()

    scripts_dir = pathlib.Path(__file__).resolve().parent
    report = Report()
    check_fixtures(report, scripts_dir)
    check_peer(report, args.client_path)
    check_session_stack(report, args.source_root)

    print(f"OMEMO post-quantum interop preflight — {CLIENT_NAME} {CLIENT_VERSION}")
    print(report.render())

    blocked = report.blocked()
    failed = report.failed()
    print()
    if failed:
        print(f"FAILED: {len(failed)} check(s) could not be evaluated.")
        for _, name, _, detail in failed:
            print(f"  - {name}: {detail}")
        return 1
    if blocked:
        print(f"BLOCKED: {len(blocked)} prerequisite(s) missing; no exchange can run.")
        print("Missing prerequisites:")
        for _, name, _, detail in blocked:
            print(f"  - {name}: {detail}")
        print()
        print("Fixtures and LunarWing loopback cannot discharge G2 or G7.")
        print("See docs/ops/OMEMO_PQ_INTEROP_RUNBOOK.md for the full runbook.")
        return 2
    print("READY: every prerequisite this script can check is present.")
    print("Run the exchange by hand and report negotiated algorithm names only.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
