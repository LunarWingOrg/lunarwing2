#!/usr/bin/env python3
"""Refuse any installed cross-spawn below the fixed release.

CVE-2026-137199 (command injection on Windows when spawning batch files) is
fixed in 7.1.0, and GHSA-w3gc-668g-rf8f bypasses that fix on the 7.x line, so
the floor is 7.1.1 (or 6.0.8 on the 6.x line). Anything unparsable fails closed.
"""

import argparse
import json
import os
import re
from pathlib import Path
from typing import Iterator

FIXED_RELEASES = {6: (6, 0, 8), 7: (7, 1, 1)}
FIXED_MAJOR = (7, 1, 1)
VERSION = re.compile(r"\A(\d+)\.(\d+)\.(\d+)\Z")


def is_fixed(version: str) -> bool:
    match = VERSION.match(version)
    if match is None:
        return False
    release = tuple(int(part) for part in match.groups())
    floor = FIXED_RELEASES.get(release[0])
    return (floor if floor is not None else FIXED_MAJOR) <= release


def manifests(root: Path) -> Iterator[Path]:
    for current, directories, files in os.walk(root, followlinks=False):
        if Path(current).name == "cross-spawn" and "package.json" in files:
            yield Path(current) / "package.json"
        directories[:] = [
            name for name in directories if not os.path.islink(os.path.join(current, name))
        ]


def offenders(root: Path) -> list[str]:
    found = []
    for manifest in manifests(root):
        try:
            document = json.loads(manifest.read_text(encoding="utf-8"))
        except (OSError, ValueError) as error:
            found.append(f"{manifest}: unreadable ({error})")
            continue
        version = document.get("version") if isinstance(document, dict) else None
        if not isinstance(version, str) or not is_fixed(version):
            found.append(f"{manifest}: {version if isinstance(version, str) else 'unversioned'}")
    return found


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("roots", nargs="+", type=Path)
    args = parser.parse_args()
    present_roots = [root for root in args.roots if root.is_dir()]
    if not present_roots:
        raise SystemExit("cross-spawn assertion: no scanned root exists: " + " ".join(map(str, args.roots)))
    found = []
    for root in present_roots:
        found.extend(offenders(root))
    if found:
        raise SystemExit("cross-spawn below the fixed release:\n" + "\n".join(found))


if __name__ == "__main__":
    main()
