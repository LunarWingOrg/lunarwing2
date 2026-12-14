#!/usr/bin/env python3
"""Tests for the protected worker-inputs artifact comparison (WI#1167)."""

from __future__ import annotations

import hashlib
import importlib.util
import pathlib
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
HELPER = ROOT / ".gitlab" / "scripts" / "verify-opencode-worker-inputs.py"
CONTEXT = "opencode4lunarwing"
SOURCE_REF = "1" * 40
COMMIT = "2" * 40
EPOCH = "1797212367"
DOCKERFILE = (
    "FROM scratch AS builder\n"
    "COPY scripts/ /build/scripts/\n"
    "COPY --from=builder /out/bin/opencode /usr/local/bin/opencode\n"
    "FROM scratch AS runtime\n"
    "COPY entrypoint.sh entrypoint-split.sh ./\n"
    "COPY scripts/ ./scripts/\n"
    "COPY config/ ./config/\n"
)
CONTEXT_FILES = (
    "entrypoint.sh",
    "entrypoint-split.sh",
    "scripts/bridge.ts",
    "scripts/bridge_test.ts",
    "scripts/task_runner_test.ts",
    "scripts/nested/plugin.ts",
    "config/settings.json",
)
TRACE = (
    "#9 [runtime 16/18] RUN cd /app && bun scripts/bridge_test.ts "
    "&& bun test scripts/task_runner_test.ts "
    "&& bun /app/scripts/nested/plugin.ts\n"
)


def load_helper():
    spec = importlib.util.spec_from_file_location("verify_opencode_worker_inputs", HELPER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


helper = load_helper()
config = helper.load_validator()


class ArtifactComparisonTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.tree = pathlib.Path(temporary.name)
        lane = self.tree / CONTEXT
        (lane / "scripts" / "nested").mkdir(parents=True)
        (lane / "config").mkdir()
        for relative in CONTEXT_FILES:
            (lane / relative).write_text(f"# {relative}\n", encoding="utf-8")
        (lane / "Dockerfile").write_text(DOCKERFILE, encoding="utf-8")
        build_script = self.tree / ".gitlab" / "scripts" / "build-worker-image.sh"
        build_script.parent.mkdir(parents=True)
        entries = [f"{CONTEXT}/Dockerfile", *(f"{CONTEXT}/{p}" for p in CONTEXT_FILES)]
        build_script.write_text(
            'case "$1" in\n'
            f"    opencode)\n        input_files='{chr(10).join(entries)}'\n"
            f"        source_ref={SOURCE_REF}\n        ;;\n"
            "esac\n",
            encoding="utf-8",
        )

    def rows(self) -> dict[str, str]:
        return {
            path.relative_to(self.tree).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in sorted(self.tree.rglob("*"))
            if path.is_file() and path.name != "build-worker-image.sh"
        }

    def manifest(self, rows: dict[str, str], *, sha: str = COMMIT, epoch: str = EPOCH) -> str:
        lines = [f"{digest}  {path}" for path, digest in sorted(rows.items())]
        lines += [
            f"source_ref  {SOURCE_REF}",
            f"source_sha  {sha}",
            f"source_date_epoch  {epoch}",
        ]
        return "\n".join(lines) + "\n"

    def compare(self, manifest: str, *, trace: str | None = None):
        return helper.compare(
            config,
            "opencode",
            CONTEXT,
            self.tree,
            manifest,
            commit=COMMIT,
            epoch=EPOCH,
            trace_text=trace,
        )

    def test_complete_artifact_matches(self):
        failures, notes = self.compare(self.manifest(self.rows()), trace=TRACE)
        self.assertEqual(failures, [])
        self.assertTrue(any("3 scripts the trace executes" in note for note in notes), notes)

    def test_missing_copied_file_is_caught(self):
        rows = self.rows()
        del rows[f"{CONTEXT}/scripts/bridge.ts"]
        failures, _ = self.compare(self.manifest(rows))
        self.assertIn(
            f"the artifact omits Dockerfile COPY input '{CONTEXT}/scripts/bridge.ts'", failures
        )

    def test_changed_digest_is_caught(self):
        rows = self.rows()
        rows[f"{CONTEXT}/entrypoint.sh"] = "0" * 64
        failures, _ = self.compare(self.manifest(rows))
        self.assertTrue(any("entrypoint.sh" in failure for failure in failures), failures)

    def test_duplicate_row_is_caught(self):
        rows = self.rows()
        duplicate = f"{rows[f'{CONTEXT}/entrypoint.sh']}  {CONTEXT}/entrypoint.sh"
        failures, _ = self.compare(self.manifest(rows) + duplicate + "\n")
        self.assertTrue(any("duplicate row" in failure for failure in failures), failures)

    def test_executed_script_without_a_row_is_caught(self):
        rows = self.rows()
        del rows[f"{CONTEXT}/scripts/nested/plugin.ts"]
        failures, _ = self.compare(self.manifest(rows), trace=TRACE)
        self.assertTrue(
            any(
                "trace executes" in failure and "nested/plugin.ts" in failure
                for failure in failures
            ),
            failures,
        )

    def test_metadata_lines_are_checked_separately(self):
        rows = self.rows()
        for manifest, expected in (
            (self.manifest(rows, sha="3" * 40), "source_sha"),
            (self.manifest(rows, epoch="1"), "source_date_epoch"),
        ):
            with self.subTest(expected=expected):
                failures, _ = self.compare(manifest)
                self.assertTrue(any(expected in failure for failure in failures), failures)
        failures, _ = self.compare(
            self.manifest(rows).replace(f"source_ref  {SOURCE_REF}", "source_ref  x")
        )
        self.assertTrue(any("source_ref" in failure for failure in failures), failures)
        failures, _ = self.compare(self.manifest(rows).replace("source_ref  ", "source_"))
        self.assertTrue(any("unrecognized line" in failure for failure in failures), failures)

    def test_checked_in_list_drift_is_reported(self):
        build_script = self.tree / ".gitlab" / "scripts" / "build-worker-image.sh"
        build_script.write_text(
            build_script.read_text(encoding="utf-8").replace(
                f"{CONTEXT}/scripts/bridge.ts\n", ""
            ),
            encoding="utf-8",
        )
        failures, _ = self.compare(self.manifest(self.rows()))
        self.assertIn(
            f"the checked-in list omits Dockerfile COPY input '{CONTEXT}/scripts/bridge.ts'",
            failures,
        )

    def test_tree_dir_mode_does_not_verify_provenance(self):
        failures, _ = helper.compare(
            config,
            "opencode",
            CONTEXT,
            self.tree,
            self.manifest(self.rows(), sha="3" * 40),
            commit=None,
            epoch=None,
            trace_text=None,
        )
        self.assertEqual(failures, [])


class RealTreeTests(unittest.TestCase):
    """The helper's readers against the checked-in lanes, not a fixture."""

    def test_checked_in_lists_cover_every_copied_input(self):
        blocks = config.worker_case_blocks(
            config.WORKER_BUILD_SCRIPT.read_text(encoding="utf-8")
        )
        for lane, context in config.OPENCODE_CONTEXT_COPY_LANES.items():
            with self.subTest(lane=lane):
                entries = [entry for entry in config.worker_input_files(blocks[lane]) if entry]
                self.assertEqual(config.opencode_context_copy_errors(lane, context, entries), [])

    def test_metadata_only_manifest_parses(self):
        rows, metadata, problems = helper.parse_manifest("source_sha  abc\n")
        self.assertEqual(rows, {})
        self.assertEqual(metadata, {"source_sha": "abc"})
        self.assertEqual(problems, [])

    def test_commit_epoch_reads_the_real_repository(self):
        epoch = helper.commit_epoch(helper.ROOT, "HEAD")
        self.assertTrue(epoch.isdigit(), epoch)

    def test_git_archive_rejects_an_unknown_commit(self):
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaises(RuntimeError):
                helper.git_archive(helper.ROOT, "0" * 40, [CONTEXT], pathlib.Path(temporary))


if __name__ == "__main__":
    unittest.main()
