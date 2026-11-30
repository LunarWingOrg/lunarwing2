#!/usr/bin/env python3
"""Test and lint every production standalone sidecar selected for this job.

The plan comes from `.gitlab/deliverables.json`: production entries whose `ci`
list names `standalone-sidecars-check` are tested and linted from their declared
manifests. Cargo's default feature set is intentional; in particular, the voice
sidecar's `onnx` feature must link the same sherpa-onnx libraries as its image.
"""

import argparse
import json
import os
import pathlib
import shlex
import shutil
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
DELIVERABLES = ROOT / ".gitlab" / "deliverables.json"
JOB_NAME = "standalone-sidecars-check"
DEFAULT_TARGET_DIR = ROOT / ".ci-cache" / "standalone-sidecars-target"
CARGO_PREFIX = ("taskset", "-c", "0-5", "cargo")


class PlanError(Exception):
    """The selected sidecar plan is invalid."""


def load_plan() -> list[dict[str, str]]:
    try:
        data = json.loads(DELIVERABLES.read_text(encoding="utf-8"))
    except OSError as error:
        raise PlanError(f"cannot read {DELIVERABLES}: {error}") from error
    except json.JSONDecodeError as error:
        raise PlanError(f"{DELIVERABLES} is not valid JSON: {error}") from error

    entries = data.get("deliverables")
    if not isinstance(entries, list):
        raise PlanError(f"{DELIVERABLES} has no deliverables list")
    selected = [
        entry for entry in entries
        if isinstance(entry, dict) and JOB_NAME in (entry.get("ci") or [])
    ]
    if not selected:
        raise PlanError(f"no deliverable names the {JOB_NAME!r} CI job")

    plan: list[dict[str, str]] = []
    seen: set[pathlib.Path] = set()
    for entry in selected:
        name = entry.get("name")
        if entry.get("status") != "production":
            raise PlanError(f"deliverable {name!r} names {JOB_NAME!r} but is not production")
        manifest = entry.get("manifest")
        if not isinstance(manifest, str) or not manifest:
            raise PlanError(f"deliverable {name!r} has no manifest")
        relative = pathlib.PurePosixPath(manifest)
        if relative.is_absolute() or ".." in relative.parts:
            raise PlanError(f"deliverable {name!r} manifest {manifest!r} is not repository-relative")
        manifest_path = ROOT / relative
        if not manifest_path.is_file():
            raise PlanError(f"deliverable {name!r} manifest {manifest!r} does not exist")
        if manifest_path in seen:
            raise PlanError(f"deliverable {name!r} repeats manifest {manifest!r}")
        seen.add(manifest_path)
        plan.append({"deliverable": str(name), "manifest": manifest})
    return plan


def require_taskset() -> None:
    if shutil.which("taskset") is None:
        raise PlanError("taskset is required for bounded Cargo execution")


def cargo_commands(manifest: str) -> list[tuple[str, list[str]]]:
    return [
        (
            "test default features",
            [*CARGO_PREFIX, "test", "-j2", "--locked", "--manifest-path", manifest],
        ),
        (
            "clippy all targets -D warnings",
            [
                *CARGO_PREFIX, "clippy", "-j2", "--locked", "--all-targets",
                "--manifest-path", manifest, "--", "-D", "warnings",
            ],
        ),
    ]


def crate_environment(unit: dict[str, str], base: dict[str, str]) -> dict[str, str]:
    env = dict(base)
    crate_dir = (ROOT / unit["manifest"]).parent
    sherpa_lib_path = crate_dir / "native-libs" / "linux-x64"
    if sherpa_lib_path.is_dir():
        env["SHERPA_LIB_PATH"] = str(sherpa_lib_path)
        runtime_path = str(sherpa_lib_path / "lib")
        if env.get("LD_LIBRARY_PATH"):
            runtime_path += os.pathsep + env["LD_LIBRARY_PATH"]
        env["LD_LIBRARY_PATH"] = runtime_path
    return env


def run_crate(unit: dict[str, str], base_env: dict[str, str]) -> list[str]:
    failures: list[str] = []
    print(f"=== {unit['deliverable']}: {unit['manifest']} ===", flush=True)
    env = crate_environment(unit, base_env)
    if env.get("SHERPA_LIB_PATH"):
        print(f"SHERPA_LIB_PATH={env['SHERPA_LIB_PATH']}", flush=True)
    for label, command in cargo_commands(unit["manifest"]):
        rendered = " ".join(shlex.quote(part) for part in command)
        print(f"--- {label}: {rendered}", flush=True)
        result = subprocess.run(command, cwd=ROOT, env=env, check=False)
        if result.returncode != 0:
            failures.append(f"{unit['deliverable']}: {label} failed ({result.returncode})")
            break
    return failures


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--list", action="store_true", help="print the plan and exit")
    parser.add_argument(
        "--target-dir",
        type=pathlib.Path,
        default=None,
        help=f"shared CARGO_TARGET_DIR (default: {DEFAULT_TARGET_DIR})",
    )
    args = parser.parse_args(argv)
    try:
        plan = load_plan()
        if not args.list:
            require_taskset()
    except PlanError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 2

    target_dir = args.target_dir or pathlib.Path(
        os.environ.get("CARGO_TARGET_DIR") or DEFAULT_TARGET_DIR
    )
    print(f"Standalone sidecars selected by .gitlab/deliverables.json ci: [{JOB_NAME}]")
    for unit in plan:
        print(f"  {unit['deliverable']}: {unit['manifest']} (default features)")
    print(f"Shared target directory: {target_dir}")
    if args.list:
        return 0

    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(target_dir)
    failures: list[str] = []
    for unit in plan:
        failures.extend(run_crate(unit, env))
    if failures:
        print(f"ERROR: {len(failures)} standalone sidecar check(s) failed:", file=sys.stderr)
        for failure in failures:
            print(f"  {failure}", file=sys.stderr)
        return 1
    print(f"All {len(plan)} production standalone sidecar(s) tested and linted clean.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
