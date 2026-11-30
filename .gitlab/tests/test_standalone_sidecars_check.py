#!/usr/bin/env python3
"""Regression tests for production standalone crate CI coverage (WI#980)."""

import contextlib
import importlib.util
import io
import json
import pathlib
import tempfile
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


config = load_module("validate_config", ROOT / ".gitlab/scripts/validate_config.py")
runner = load_module(
    "standalone_sidecars_check", ROOT / ".gitlab/scripts/standalone-sidecars-check.py"
)


def merged_ci():
    merged = {}
    for path in sorted((ROOT / ".gitlab" / "ci").glob("*.yml")):
        merged = config.merge_ci_hashes(merged, config.load_yaml(path))
    return merged


def sidecar(ci=("standalone-deliverables", "standalone-sidecars-check")):
    return {
        "name": "ocr-sidecar",
        "status": "production",
        "owner": "sidecars",
        "manifest": "projects/ocr-sidecar/Cargo.toml",
        "lockfile": "projects/ocr-sidecar/Cargo.lock",
        "targets": ["lunarwing-ocr-sidecar"],
        "ci": list(ci),
        "triggers": ["projects/ocr-sidecar/**"],
    }


class StandaloneCompileCoverageTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.inventory = self.root / "deliverables.json"
        self.write_inventory([sidecar()])
        self.jobs = {
            "standalone-deliverables": {
                "script": ["python3 .gitlab/scripts/standalone-deliverables.py"]
            },
            "standalone-sidecars-check": {
                "script": ["python3 .gitlab/scripts/standalone-sidecars-check.py"]
            },
        }

    def write_inventory(self, entries):
        self.inventory.write_text(
            json.dumps({"schema": 1, "deliverables": entries}), encoding="utf-8"
        )

    def errors(self):
        errors = []
        with mock.patch.multiple(config, ROOT=self.root, DELIVERABLES=self.inventory):
            config.validate_standalone_compile_coverage(self.jobs, errors)
        return errors

    def test_plan_runner_covers_sidecar(self):
        self.assertEqual(self.errors(), [])

    def test_metadata_only_job_does_not_cover_sidecar(self):
        self.write_inventory([sidecar(ci=["standalone-deliverables"])])
        self.assertTrue(any("names no blocking CI job" in error for error in self.errors()))

    def test_allow_failure_does_not_cover_sidecar(self):
        self.jobs["standalone-sidecars-check"]["allow_failure"] = True
        self.assertTrue(self.errors())

    def test_hollow_sidecar_job_does_not_cover_sidecar(self):
        self.jobs["standalone-sidecars-check"]["script"] = ["echo not compiling"]
        self.assertTrue(self.errors())

    def test_sidecar_runner_does_not_count_as_a_wasm_tool_build(self):
        self.assertFalse(
            config.compiling_job_covers(
                "standalone-sidecars-check", "tools-src/x", self.jobs
            )
        )

    def test_direct_cargo_command_covers_root_level_crate(self):
        self.jobs["builds-ocr"] = {
            "script": ["cargo test --manifest-path projects/ocr-sidecar/Cargo.toml"]
        }
        self.write_inventory([sidecar(ci=["standalone-deliverables", "builds-ocr"])])
        self.assertEqual(self.errors(), [])

    def test_real_tree_standalone_crates_are_covered(self):
        errors = []
        config.validate_standalone_compile_coverage(merged_ci(), errors)
        self.assertEqual(errors, [])


class StandaloneSidecarRunnerTests(unittest.TestCase):
    def test_real_plan_contains_both_production_sidecars(self):
        plan = runner.load_plan()
        self.assertEqual(
            {unit["deliverable"] for unit in plan}, {"ocr-sidecar", "voice-sidecar"}
        )

    def test_commands_test_and_lint_default_features_with_two_jobs(self):
        for unit in runner.load_plan():
            with self.subTest(crate=unit["deliverable"]):
                commands = runner.cargo_commands(unit["manifest"])
                self.assertEqual(
                    commands[0][1][:5], ["taskset", "-c", "0-5", "cargo", "test"]
                )
                self.assertEqual(
                    commands[1][1][:5], ["taskset", "-c", "0-5", "cargo", "clippy"]
                )
                for _, command in commands:
                    self.assertIn("-j2", command)
                    self.assertIn("--locked", command)
                    self.assertNotIn("--no-default-features", command)
                self.assertIn("--all-targets", commands[1][1])
                self.assertEqual(commands[1][1][-2:], ["-D", "warnings"])

    def test_missing_taskset_refuses_to_start_cargo(self):
        stderr = io.StringIO()
        with (
            mock.patch.object(runner.shutil, "which", return_value=None),
            mock.patch.object(runner.subprocess, "run") as cargo_run,
            contextlib.redirect_stderr(stderr),
        ):
            self.assertEqual(runner.main([]), 2)
        self.assertIn("taskset is required for bounded Cargo execution", stderr.getvalue())
        cargo_run.assert_not_called()

    def test_voice_environment_uses_checked_native_libraries(self):
        voice = next(
            unit for unit in runner.load_plan() if unit["deliverable"] == "voice-sidecar"
        )
        env = runner.crate_environment(voice, {"LD_LIBRARY_PATH": "/existing"})
        expected = str(ROOT / "projects/voice-sidecar/native-libs/linux-x64")
        self.assertEqual(env["SHERPA_LIB_PATH"], expected)
        self.assertEqual(env["LD_LIBRARY_PATH"], expected + "/lib:/existing")


class StandaloneSidecarJobShapeTests(unittest.TestCase):
    def setUp(self):
        self.jobs = merged_ci()

    def errors(self):
        errors = []
        config.validate_standalone_sidecars_check_shape(self.jobs, errors)
        return errors

    def test_committed_shape_passes(self):
        self.assertEqual(self.errors(), [])

    def test_allow_failure_fails(self):
        self.jobs["standalone-sidecars-check"]["allow_failure"] = True
        self.assertTrue(any("blocking" in error for error in self.errors()))

    def test_release_branch_rule_is_required(self):
        job = self.jobs["standalone-sidecars-check"]
        job["rules"] = [
            rule for rule in job["rules"] if rule.get("if") != config.FULL_VALIDATION_RULES[3]
        ]
        self.assertTrue(any("aragents" in error for error in self.errors()))

    def test_nested_sidecar_files_must_start_the_job(self):
        job = self.jobs["standalone-sidecars-check"]
        for rule in job["rules"]:
            if "merge_request_event" in str(rule.get("if", "")):
                rule["changes"] = ["projects/ocr-sidecar/**", "projects/voice-sidecar/**"]
        self.assertTrue(any("do not cover trigger" in error for error in self.errors()))


if __name__ == "__main__":
    unittest.main()
