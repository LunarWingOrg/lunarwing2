#!/usr/bin/env python3
"""Compare a candidate's worker-inputs.sha256 with the tree that built it.

WI#1167 (box 3): a protected OpenCode candidate publishes per-file promotion
evidence, and that evidence has to be checked against the revision the image
was built from — the source SHA, the upstream ref, the source epoch, every
path and digest, the local files the Dockerfile copies, and the scripts the
job trace shows the build executing. `validate_config.py` stays the CI gate on
the checked-in lists; this is the read-only comparison of what a job actually
published.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import io
import pathlib
import re
import subprocess
import sys
import tarfile
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
VALIDATOR = ROOT / ".gitlab" / "scripts" / "validate_config.py"
BUILD_SCRIPT = ".gitlab/scripts/build-worker-image.sh"
ROW = re.compile(r"^([0-9a-f]{64})  (.+)$")
METADATA = re.compile(r"^(source_ref|source_sha|source_date_epoch)  (.*)$")
SOURCE_REF = re.compile(r"(?m)^        source_ref=(\S+)$")
SCRIPT_TOKEN = re.compile(r"scripts/[\w./-]+\.(?:ts|py|mjs|js|json|sh)")
METADATA_KEYS = ("source_ref", "source_sha", "source_date_epoch")


def load_validator():
    spec = importlib.util.spec_from_file_location("validate_config", VALIDATOR)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def parse_manifest(text: str) -> tuple[dict[str, str], dict[str, str], list[str]]:
    """File rows (path -> digest), metadata lines and parse problems."""
    rows: dict[str, str] = {}
    metadata: dict[str, str] = {}
    problems: list[str] = []
    for number, line in enumerate(text.splitlines(), start=1):
        if not line.strip():
            continue
        row = ROW.match(line)
        if row is not None:
            digest, path = row.groups()
            if path in rows:
                problems.append(f"line {number}: duplicate row for {path!r}")
            rows[path] = digest
            continue
        meta = METADATA.match(line)
        if meta is None:
            problems.append(f"line {number}: unrecognized line {line!r}")
            continue
        key, value = meta.groups()
        if key in metadata:
            problems.append(f"line {number}: duplicate {key} line")
        metadata[key] = value
    return rows, metadata, problems


def git_archive(repo: pathlib.Path, commit: str, paths: list[str], destination: pathlib.Path) -> None:
    """Materialize `paths` of `commit` so the validator's readers can run."""
    result = subprocess.run(
        ["git", "archive", "--format=tar", commit, "--", *paths],
        cwd=repo,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        detail = result.stderr.decode(errors="replace").strip()
        raise RuntimeError(f"git archive {commit} failed: {detail}")
    with tarfile.open(fileobj=io.BytesIO(result.stdout)) as archive:
        archive.extractall(destination, filter="data")


def commit_epoch(repo: pathlib.Path, commit: str) -> str:
    result = subprocess.run(
        ["git", "show", "-s", "--format=%ct", commit],
        cwd=repo,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0 or not result.stdout.strip():
        raise RuntimeError(f"cannot read the commit timestamp of {commit}")
    return result.stdout.strip()


def trace_scripts(text: str, tree: pathlib.Path, context: str) -> set[str]:
    """Lane files the trace names as a build step, resolved against the tree.

    Upstream and build-tree paths (`packages/…`, `/build/…`) are filtered out
    by resolving against the lane directory; only a path that exists there is
    a local build input.
    """
    scripts: set[str] = set()
    for token in SCRIPT_TOKEN.findall(text):
        parts = token.split("/")
        while parts and not (tree / context / "/".join(parts)).is_file():
            parts.pop()
        if len(parts) < 2:
            continue
        scripts.add(f"{context}/{'/'.join(parts)}")
    return scripts


def check_rows(config, tree: pathlib.Path, rows: dict[str, str]) -> list[str]:
    """Every row must name a safe path that exists with that digest."""
    failures: list[str] = []
    for path, digest in sorted(rows.items()):
        if config.safe_relative_path(path) is None:
            failures.append(f"row {path!r} is not a safe relative path")
            continue
        candidate = tree / path
        if not candidate.is_file():
            failures.append(f"row {path!r} does not exist in the build tree")
            continue
        actual = hashlib.sha256(candidate.read_bytes()).hexdigest()
        if actual != digest:
            failures.append(
                f"row {path!r} records {digest[:12]} but the tree hashes {actual[:12]}"
            )
    return failures


def required_inputs(config, lane: str, context: str, tree: pathlib.Path) -> tuple[set[str], list[str]]:
    """The Dockerfile plus every local file it copies from its own context."""
    dockerfile = tree / context / "Dockerfile"
    if not dockerfile.is_file():
        return set(), [f"{context}/Dockerfile is missing from the build tree"]
    try:
        sources = config.context_local_copy_sources(
            dockerfile.read_text(encoding="utf-8"), context
        )
    except ValueError as exc:
        return set(), [f"cannot inspect Dockerfile COPY inputs: {exc}"]
    required = {f"{context}/Dockerfile"}
    for source in sorted(sources):
        required.update(config.context_copy_input_files(source))
    return required, []


def check_metadata(
    metadata: dict[str, str],
    block: str,
    *,
    commit: str | None,
    epoch: str | None,
) -> list[str]:
    """The three provenance lines must match the build script and revision."""
    failures = [f"manifest has no {key} line" for key in METADATA_KEYS if key not in metadata]
    match = SOURCE_REF.search(block)
    if match is None:
        failures.append("the build script declares no source_ref for this lane")
    elif metadata.get("source_ref") != match.group(1):
        failures.append(
            f"source_ref {metadata.get('source_ref')!r} differs from the build script "
            f"pin {match.group(1)!r}"
        )
    if commit is not None and metadata.get("source_sha") != commit:
        failures.append(f"source_sha {metadata.get('source_sha')!r} is not {commit}")
    if epoch is not None and metadata.get("source_date_epoch") != epoch:
        failures.append(
            f"source_date_epoch {metadata.get('source_date_epoch')!r} is not the commit "
            f"timestamp {epoch}"
        )
    return failures


def compare(
    config,
    lane: str,
    context: str,
    tree: pathlib.Path,
    manifest_text: str,
    *,
    commit: str | None,
    epoch: str | None,
    trace_text: str | None,
) -> tuple[list[str], list[str]]:
    """Failures and notes for one candidate artifact against one tree."""
    original = (config.ROOT, config.WORKER_BUILD_SCRIPT)
    config.ROOT = tree
    config.WORKER_BUILD_SCRIPT = tree / BUILD_SCRIPT
    try:
        rows, metadata, failures = parse_manifest(manifest_text)
        failures.extend(check_rows(config, tree, rows))
        required, source_failures = required_inputs(config, lane, context, tree)
        failures.extend(source_failures)
        failures.extend(
            f"the artifact omits Dockerfile COPY input {path!r}"
            for path in sorted(required - rows.keys())
        )
        build_script = (tree / BUILD_SCRIPT).read_text(encoding="utf-8")
        block = config.worker_case_blocks(build_script).get(lane, "")
        entries = [entry for entry in config.worker_input_files(block) if entry]
        failures.extend(
            f"the checked-in list omits {error.split('omits ', 1)[-1]}"
            if "omits " in error
            else f"the checked-in list is unreadable: {error}"
            for error in config.opencode_context_copy_errors(lane, context, entries)
        )
        failures.extend(check_metadata(metadata, block, commit=commit, epoch=epoch))
        executed: set[str] = set()
        if trace_text is not None:
            executed = trace_scripts(trace_text, tree, context)
            failures.extend(
                f"the job trace executes {path!r} but the artifact has no row for it"
                for path in sorted(executed - rows.keys())
            )
    finally:
        config.ROOT, config.WORKER_BUILD_SCRIPT = original
    notes = [
        f"{lane}: {len(rows)} file rows, {len(required)} local inputs the Dockerfile "
        f"copies or reads, {len(executed)} scripts the trace executes",
        f"{len(rows.keys() - required)} row(s) beyond the COPY-derived set",
    ]
    return failures, notes


def main(argv: list[str] | None = None) -> int:
    config = load_validator()
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--lane", required=True, choices=sorted(config.OPENCODE_CONTEXT_COPY_LANES)
    )
    parser.add_argument(
        "--manifest", required=True, type=pathlib.Path,
        help="the candidate job's worker-inputs.sha256 artifact",
    )
    parser.add_argument("--trace", type=pathlib.Path, help="the candidate job trace")
    parser.add_argument(
        "--repo", type=pathlib.Path, default=ROOT, help="repository holding --commit"
    )
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--commit", help="revision the candidate was built from")
    source.add_argument("--tree-dir", type=pathlib.Path, help="exported tree instead")
    args = parser.parse_args(argv)
    context = config.OPENCODE_CONTEXT_COPY_LANES[args.lane]
    try:
        manifest_text = args.manifest.read_text(encoding="utf-8")
        trace_text = args.trace.read_text(encoding="utf-8", errors="replace") if args.trace else None
    except OSError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    with tempfile.TemporaryDirectory() as temporary:
        epoch = None
        if args.commit is not None:
            tree = pathlib.Path(temporary)
            try:
                git_archive(args.repo, args.commit, [context, BUILD_SCRIPT], tree)
                epoch = commit_epoch(args.repo, args.commit)
            except RuntimeError as exc:
                print(f"ERROR: {exc}", file=sys.stderr)
                return 2
        else:
            tree = args.tree_dir
        failures, notes = compare(
            config, args.lane, context, tree, manifest_text,
            commit=args.commit, epoch=epoch, trace_text=trace_text,
        )

    for note in notes:
        print(note)
    if args.commit is None:
        print("tree-dir mode: source_sha and source_date_epoch are not verified")
    for failure in failures:
        print(f"FAIL: {failure}")
    print("RESULT: mismatch" if failures else "RESULT: artifact matches the build tree")
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
