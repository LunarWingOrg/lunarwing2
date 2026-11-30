#!/usr/bin/env python3
"""Keep ic's vendored git-source replacements aligned with tracked lockfiles."""

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
from urllib.parse import parse_qsl, urlsplit


ROOT = Path(__file__).resolve().parents[2]
CONFIG = ROOT / "ic/.cargo/config.toml"
CARGO_CI = ROOT / ".gitlab/scripts/cargo-ci.sh"
VENDORED_SOURCES = "vendored-sources"


def tracked_lockfiles() -> list[Path]:
    output = subprocess.run(
        ["git", "ls-files", "--", "ic/Cargo.lock", "ic/**/Cargo.lock"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return [
        ROOT / relative
        for relative in output.splitlines()
        if not relative.startswith("ic/vendor/")
    ]


def locked_git_sources(lockfiles: list[Path]) -> dict[str, set[Path]]:
    sources: dict[str, set[Path]] = {}
    for lockfile in lockfiles:
        with lockfile.open("rb") as handle:
            packages = tomllib.load(handle).get("package", [])
        for package in packages:
            source = package.get("source", "")
            if source.startswith("git+"):
                canonical = source.split("#", 1)[0]
                sources.setdefault(canonical, set()).add(lockfile)
    return sources


def definition_errors(source_id: str, table: dict) -> list[str]:
    parsed = urlsplit(source_id.removeprefix("git+"))
    expected_url = parsed._replace(query="", fragment="").geturl()
    errors = []
    if table.get("git") != expected_url:
        errors.append(f"{source_id}: source table must define git = {expected_url!r}")
    expected_query = dict(parse_qsl(parsed.query, keep_blank_values=True))
    for field in ("rev", "branch", "tag"):
        expected = expected_query.get(field)
        if expected is not None and table.get(field) != expected:
            errors.append(
                f"{source_id}: source table must define {field} = {expected!r}"
            )
        if expected is None and field in table:
            errors.append(f"{source_id}: unexpected {field} in source table")
    return errors


def audit_git_sources(
    config_path: Path, locked: dict[str, set[Path]]
) -> list[str]:
    with config_path.open("rb") as handle:
        source_tables = tomllib.load(handle).get("source", {})
    configured = {name for name in source_tables if name.startswith("git+")}
    required = set(locked)
    errors = []
    for source_id in sorted(required - configured):
        roots = ", ".join(str(path) for path in sorted(locked[source_id]))
        errors.append(
            f"missing vendored replacement for {source_id} (required by {roots})"
        )
    for source_id in sorted(configured - required):
        errors.append(f"stale vendored git-source replacement: {source_id}")
    for source_id in sorted(required & configured):
        table = source_tables[source_id]
        if table.get("replace-with") != VENDORED_SOURCES:
            errors.append(
                f"{source_id}: replace-with must be {VENDORED_SOURCES!r}"
            )
        errors.extend(definition_errors(source_id, table))
    return errors


def run_offline_metadata(lockfiles: list[Path]) -> int:
    for lockfile in lockfiles:
        manifest = lockfile.with_name("Cargo.toml")
        with tempfile.TemporaryDirectory(prefix="lunarwing-vendor-offline-") as home:
            env = os.environ.copy()
            env["CARGO_HOME"] = home
            print(
                f"vendor-git-sources: offline metadata for {manifest.relative_to(ROOT)} "
                "with an empty CARGO_HOME",
                flush=True,
            )
            subprocess.run(
                [
                    "bash",
                    str(CARGO_CI),
                    "metadata",
                    "--offline",
                    "--locked",
                    "--format-version",
                    "1",
                    "--manifest-path",
                    str(manifest),
                ],
                cwd=ROOT,
                env=env,
                stdout=subprocess.DEVNULL,
                check=True,
            )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--offline",
        action="store_true",
        help="also resolve every affected lock root with a fresh empty CARGO_HOME",
    )
    args = parser.parse_args()
    try:
        locked = locked_git_sources(tracked_lockfiles())
        errors = audit_git_sources(CONFIG, locked)
        if errors:
            for error in errors:
                print(f"vendor-git-sources: ERROR {error}", file=sys.stderr)
            return 1
        lockfiles = sorted({path for paths in locked.values() for path in paths})
        print(
            f"vendor-git-sources: {len(locked)} git source(s) across "
            f"{len(lockfiles)} lock root(s) match {CONFIG.relative_to(ROOT)}"
        )
        if args.offline:
            return run_offline_metadata(lockfiles)
    except (OSError, subprocess.CalledProcessError, tomllib.TOMLDecodeError) as error:
        print(f"vendor-git-sources: ERROR {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
