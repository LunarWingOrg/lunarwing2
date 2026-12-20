#!/usr/bin/env python3
"""Regression checks for the required gates that failed in pipeline #4679."""

import copy
import datetime
import hashlib
import importlib.util
import io
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


ROOT = pathlib.Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("validate_config", ROOT / ".gitlab/scripts/validate_config.py")
config = importlib.util.module_from_spec(spec)
spec.loader.exec_module(config)


class WorkerSnapshotSecurityTests(unittest.TestCase):
    SNAPSHOT = "20261105T082236Z"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.dockerfiles = {
            name: self.root / f"{name}.Dockerfile"
            for name in (
                "KIMI_DOCKERFILE", "PEBBLE_DOCKERFILE",
                "OPENCODE_DOCKERFILE", "OPENCODE2_DOCKERFILE", "LUNARDEPTH_DOCKERFILE",
                "SANDBOX_DOCKERFILE",
            )
        }
        for path in self.dockerfiles.values():
            path.write_text(f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n", encoding="utf-8")

    # Floor well below every fixture timestamp so only the case under test
    # can produce an error.
    FLOOR = "20260101T000000Z"

    def errors(self, snapshot=SNAPSHOT, floor=FLOOR, **variables):
        errors = []
        with mock.patch.multiple(config, **self.dockerfiles):
            # The real floor is whatever the checkout released; pin it so the
            # fixture timestamps stay valid independent of local git tags.
            # Both halves of the floor are pinned below the fixture
            # timestamp (or set explicitly by the case under test).
            patched = mock.patch.multiple(
                config, release_snapshot_floor=mock.Mock(return_value=floor),
                SNAPSHOT_CVE_FLOOR=floor,
            )
            with patched:
                config.validate_worker_snapshots(
                    {"CI_DEBIAN_SNAPSHOT": snapshot, **variables}, errors
                )
        return errors

    def test_matching_fixed_snapshot_passes(self):
        self.assertEqual(self.errors(), [])

    def test_every_worker_rejects_missing_stale_or_shadowed_snapshot(self):
        for name, path in self.dockerfiles.items():
            original = path.read_text(encoding="utf-8")
            for text in (
                "", "ARG DEBIAN_SNAPSHOT=20261017T082437Z\n",
                original + "ARG DEBIAN_SNAPSHOT=20261017T082437Z\n",
            ):
                with self.subTest(worker=name, text=text):
                    path.write_text(text, encoding="utf-8")
                    self.assertTrue(any(str(path) in error for error in self.errors()))
                    path.write_text(original, encoding="utf-8")
            with self.subTest(worker=name, missing=True):
                path.unlink()
                self.assertTrue(any(str(path) in error for error in self.errors()))
                path.write_text(original, encoding="utf-8")

    def test_consistent_but_vulnerable_snapshot_is_rejected(self):
        stale = "20261017T082437Z"
        for path in self.dockerfiles.values():
            path.write_text(f"ARG DEBIAN_SNAPSHOT={stale}\n", encoding="utf-8")
        self.assertEqual(
            self.errors(stale, floor="20261105T082236Z"),
            [
                "CI_DEBIAN_SNAPSHOT predates the CVE-2026-109518 APT fixes",
                *(
                    f"{path} ARG DEBIAN_SNAPSHOT predates the CVE-2026-109518 APT fixes"
                    for path in self.dockerfiles.values()
                ),
            ],
        )

    def test_every_worker_rejects_a_consistent_stale_override(self):
        stale = "20261017T082437Z"
        for name, path in self.dockerfiles.items():
            original = path.read_text(encoding="utf-8")
            path.write_text(f"ARG DEBIAN_SNAPSHOT={stale}\n", encoding="utf-8")
            with self.subTest(worker=name):
                self.assertTrue(
                    any(
                        str(path) in error and "APT fixes" in error
                        for error in self.errors(stale, floor="20261105T082236Z")
                    ),
                )
            path.write_text(original, encoding="utf-8")

    def test_missing_or_malformed_ci_snapshot_is_rejected(self):
        for snapshot in ("", "latest", "2026-10-24"):
            with self.subTest(snapshot=snapshot):
                self.assertTrue(self.errors(snapshot))

    def test_sandbox_dockerfile_is_gated_with_the_workers(self):
        # WI#1062: the sandbox image runs tenant `shell` commands, so it is a
        # sixth pin; drifting alone must fail the same tie as a worker.
        path = self.dockerfiles["SANDBOX_DOCKERFILE"]
        path.write_text("ARG DEBIAN_SNAPSHOT=20261106T000000Z\n", encoding="utf-8")
        self.assertTrue(any(str(path) in error for error in self.errors()))
        path.unlink()
        self.assertTrue(any(str(path) in error for error in self.errors()))

    def test_sandbox_override_variable_must_match_ci(self):
        self.assertEqual(self.errors(LUNARWING_MT_SANDBOX_DEBIAN_SNAPSHOT=self.SNAPSHOT), [])
        errors = self.errors(LUNARWING_MT_SANDBOX_DEBIAN_SNAPSHOT="20261206T000000Z")
        self.assertTrue(
            any("LUNARWING_MT_SANDBOX_DEBIAN_SNAPSHOT must match" in error for error in errors)
        )

    def test_release_floor_is_the_newest_shipped_snapshot(self):
        # A complete revert of the refresh must be refused outright.
        errors = self.errors("20261105T082236Z", floor="20261205T023315Z")
        self.assertTrue(
            any("CI_DEBIAN_SNAPSHOT predates" in error for error in errors),
            errors,
        )

    def test_release_floor_reads_tags_and_skips_untagged_history(self):
        with mock.patch.object(config, "ROOT", self.root), mock.patch.object(
            config, "DEFAULTS", self.root / "defaults.yml"
        ), mock.patch.object(config.subprocess, "run") as run:
            run.side_effect = [
                mock.Mock(returncode=0, stdout="v2.0.0.0\nnot-a-tag\nv2.2.4.0\n"),
                mock.Mock(returncode=0, stdout='variables:\n  CI_DEBIAN_SNAPSHOT: "20261205T023315Z"\n'),
                mock.Mock(returncode=1, stdout=""),
            ]
            self.assertEqual(config.release_snapshot_floor(), "20261205T023315Z")
        with mock.patch.object(config.subprocess, "run", side_effect=FileNotFoundError):
            self.assertIsNone(config.release_snapshot_floor())

    def test_checked_in_snapshots_pass(self):
        variables = config.load_yaml(ROOT / ".gitlab/ci/defaults.yml")["variables"]
        errors = []
        config.validate_worker_snapshots(variables, errors)
        self.assertEqual(errors, [])

    def test_main_enforces_snapshot_security(self):
        with mock.patch.object(config, "validate_worker_snapshots") as validator:
            with mock.patch("sys.stdout", new_callable=io.StringIO):
                self.assertEqual(config.main(), 0)
        validator.assert_called_once()


class CaveponyReleaseTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.files = {
            "ic/registry/tools/cavepony-tool.json": json.dumps({"version": "0.4.3"}),
            "ic/tools-src/cavepony/cavepony-tool.capabilities.json": json.dumps({"version": "0.4.3"}),
            "ic/tools-src/cavepony/Cargo.toml": '[package]\nname = "cavepony-tool"\nversion = "0.4.3"\n',
            "ic/tools-src/cavepony/Cargo.lock": 'version = 4\n[[package]]\nname = "cavepony-tool"\nversion = "0.4.3"\n',
        }
        for relative, text in self.files.items():
            path = self.root / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        self.jobs = {"cavepony-wasm": {"variables": {"CAVEPONY_EXPECTED_VERSION": "0.4.3"}}}

    def errors(self):
        errors = []
        with mock.patch.object(config, "ROOT", self.root):
            config.validate_cavepony_version(self.jobs, errors)
        return errors

    def test_consistent_release_passes(self):
        self.assertEqual(self.errors(), [])

    def test_each_stale_version_fails(self):
        for relative, text in self.files.items():
            with self.subTest(file=relative):
                path = self.root / relative
                path.write_text(text.replace("0.4.3", "0.4.2"), encoding="utf-8")
                self.assertTrue(any(relative in error for error in self.errors()))
                path.write_text(text, encoding="utf-8")
        self.jobs["cavepony-wasm"]["variables"]["CAVEPONY_EXPECTED_VERSION"] = "0.4.2"
        self.assertEqual(len(self.errors()), 4)

    def test_missing_or_malformed_metadata_fails(self):
        for relative, text in self.files.items():
            with self.subTest(file=relative):
                path = self.root / relative
                path.unlink()
                self.assertTrue(any(relative in error for error in self.errors()))
                path.write_text("not valid JSON or TOML", encoding="utf-8")
                self.assertTrue(any(relative in error for error in self.errors()))
                path.write_text(text, encoding="utf-8")

    def test_missing_or_invalid_ci_expectation_fails(self):
        for version in (None, "", "0.4", 43):
            with self.subTest(version=version):
                self.jobs["cavepony-wasm"]["variables"]["CAVEPONY_EXPECTED_VERSION"] = version
                self.assertTrue(self.errors())

    def test_missing_or_duplicate_local_package_fails(self):
        relative = "ic/tools-src/cavepony/Cargo.lock"
        path = self.root / relative
        text = self.files[relative]
        for invalid in (text.replace("cavepony-tool", "other-tool"), text + text[text.index("[[package]]"):]):
            with self.subTest(lock=invalid):
                path.write_text(invalid, encoding="utf-8")
                self.assertTrue(self.errors())


class FullValidationTests(unittest.TestCase):
    def setUp(self):
        self.defaults = config.load_yaml(ROOT / ".gitlab/ci/defaults.yml")
        self.merged = {}
        for include in config.EXPECTED_INCLUDES:
            self.merged.update(config.load_yaml(ROOT / include.lstrip("/")))

    def test_checked_in_rules_and_jobs_match_context_contract(self):
        errors = []
        config.validate_release_gates(self.merged, self.defaults, errors)
        config.validate_cavepony_version(self.merged, errors)
        config.validate_test_shapes(self.merged, errors)
        self.assertEqual(errors, [])

    def test_versioned_integration_mrs_get_full_validation(self):
        for target in ("master", "aragents/kimil00p/v2.1.4.0"):
            with self.subTest(target=target):
                self.assertTrue(config.matches_full_validation_context({"source": "merge_request_event", "target": target}))
        self.assertFalse(config.matches_full_validation_context({"source": "merge_request_event", "target": "feature/other"}))

    def test_scratch_branch_full_validation_is_opt_in(self):
        context = {"source": "push", "branch": "cmc/g1/v2.1.4.0"}
        self.assertFalse(config.matches_full_validation_context(context))
        self.assertTrue(config.matches_full_validation_context({**context, "full_validation": "1"}))
        self.assertFalse(config.matches_full_validation_context({**context, "full_validation": "0"}))

    def test_removing_integration_mr_rule_is_rejected(self):
        defaults = copy.deepcopy(self.defaults)
        rules = defaults[".full-validation-context"]["rules"]
        rules[:] = [rule for rule in rules if "CI_MERGE_REQUEST_TARGET_BRANCH_NAME =~" not in rule.get("if", "")]
        errors = []
        config.validate_release_gates(self.merged, defaults, errors)
        self.assertTrue(any("canonical predicate" in error for error in errors))

    def test_secret_history_advisory_contract_holds_on_the_real_tree(self):
        errors = []
        config.validate_secret_history_advisory(self.merged, errors)
        self.assertEqual(errors, [])

    def test_secret_history_advisory_cannot_become_blocking(self):
        for name, mutate in (
            ("allow_failure dropped", lambda job: job.pop("allow_failure")),
            ("allow_failure false", lambda job: job.update(allow_failure=False)),
            ("rule-level allow_failure", lambda job: job["rules"][0].update(allow_failure=False)),
        ):
            with self.subTest(name=name):
                merged = copy.deepcopy(self.merged)
                mutate(merged["secret-history-advisory"])
                errors = []
                config.validate_secret_history_advisory(merged, errors)
                self.assertTrue(errors, "a blocking history scan is the v2.2.5.1 failure mode")

    def test_secret_history_advisory_cannot_be_weakened_or_removed(self):
        mutations = (
            ("job removed", lambda merged: merged.pop("secret-history-advisory")),
            ("tag trigger", lambda merged: merged["secret-history-advisory"]["rules"].insert(
                0, {"if": '$CI_COMMIT_TAG'}
            )),
            ("merge request trigger", lambda merged: merged["secret-history-advisory"]["rules"].insert(
                0, {"if": '$CI_PIPELINE_SOURCE == "merge_request_event"'}
            )),
            ("schedule rule dropped", lambda merged: merged["secret-history-advisory"]["rules"].pop(0)),
            ("scanner bypass", lambda merged: merged["secret-history-advisory"].update(
                script=["gitleaks version"]
            )),
            ("hook bypass", lambda merged: merged["secret-history-advisory"].update(
                before_script=["exit 0"]
            )),
            ("shallow checkout", lambda merged: merged["secret-history-advisory"]["variables"].update(
                GIT_DEPTH="20"
            )),
        )
        for name, mutate in mutations:
            with self.subTest(name=name):
                merged = copy.deepcopy(self.merged)
                mutate(merged)
                errors = []
                config.validate_secret_history_advisory(merged, errors)
                self.assertTrue(errors, f"{name} left git history unmonitored")

    def test_secret_history_harness_contract_holds_on_the_real_tree(self):
        errors = []
        config.validate_secret_history_harness(self.merged, errors)
        self.assertEqual(errors, [])

    def test_secret_history_harness_cannot_become_blocking_or_bypass_fixtures(self):
        mutations = (
            ("job removed", lambda merged: merged.pop("secret-history-advisory-regression")),
            ("allow_failure dropped", lambda merged: merged["secret-history-advisory-regression"].pop("allow_failure")),
            ("allow_failure false", lambda merged: merged["secret-history-advisory-regression"].update(allow_failure=False)),
            ("tag trigger", lambda merged: merged["secret-history-advisory-regression"]["rules"].insert(
                0, {"if": '$CI_COMMIT_TAG'}
            )),
            ("harness bypass", lambda merged: merged["secret-history-advisory-regression"].update(
                script=["gitleaks version"]
            )),
            ("scan this repository", lambda merged: merged["secret-history-advisory-regression"].update(
                script=["bash .gitlab/scripts/scan-secret-history.sh"]
            )),
            ("hook bypass", lambda merged: merged["secret-history-advisory-regression"].update(
                before_script=["exit 0"]
            )),
        )
        for name, mutate in mutations:
            with self.subTest(name=name):
                merged = copy.deepcopy(self.merged)
                mutate(merged)
                errors = []
                config.validate_secret_history_harness(merged, errors)
                self.assertTrue(errors, f"{name} was accepted")

    def test_unlocked_cavepony_build_is_rejected(self):
        self.merged["cavepony-wasm"]["script"] = [command.replace(" --locked", "") for command in self.merged["cavepony-wasm"]["script"]]
        errors = []
        config.validate_test_shapes(self.merged, errors)
        self.assertTrue(any("cavepony-wasm" in error for error in errors))

    def test_dropping_required_target_from_postgres_lane_is_rejected(self):
        # WI#1083: the PostgreSQL TLS KEX wire proof must stay in the lane,
        # together with the bootstrap that gives it a PG 18 server instead of
        # letting it self-skip.
        job = "rust-test-postgres-integration"
        original = self.merged[job]["script"]
        for target in (
            "postgres_cron_retention",
            "postgres_history_pagination",
            "job_estimate_postgres",
            "kawarimi_import_index_consistency_postgres",
            "db_tls_kex_policy",
        ):
            with self.subTest(target=target):
                self.merged[job]["script"] = [
                    command.replace(f" --test {target}", "") for command in original
                ]
                errors = []
                config.validate_test_shapes(self.merged, errors)
                self.assertTrue(any(job in error for error in errors), errors)
        self.merged[job]["script"] = [
            command
            for command in original
            if "install-pg-tls-kex-test-server.sh" not in command
        ]
        errors = []
        config.validate_test_shapes(self.merged, errors)
        self.assertTrue(any(job in error for error in errors), errors)

    def test_dropping_a_required_target_from_the_kex_lane_is_rejected(self):
        # WI#1074: every wire proof must stay in the list, together with the
        # sshd bootstrap that lets ssh_kex_policy run instead of self-skip.
        job = "rust-test-kex-policy"
        original = self.merged[job]["script"]
        for removed in (
            " --test tls_kex_policy",
            " --test tls_kex_reqwest",
            " --test ssh_kex_policy",
        ):
            with self.subTest(removed=removed):
                self.merged[job]["script"] = [
                    command.replace(removed, "") for command in original
                ]
                errors = []
                config.validate_test_shapes(self.merged, errors)
                self.assertTrue(any(job in error for error in errors), errors)
        self.merged[job]["script"] = [
            command
            for command in original
            if "install-ssh-kex-test-server.sh" not in command
        ]
        errors = []
        config.validate_test_shapes(self.merged, errors)
        self.assertTrue(any(job in error for error in errors), errors)

    def test_full_validation_does_not_widen_worker_publication(self):
        errors = []
        config.validate_worker_publication(self.merged, errors)
        self.assertEqual(errors, [])
        for template in (".worker-candidate", ".worker-scan", ".worker-promotion"):
            for condition in config.rule_conditions(self.merged[template]):
                with self.subTest(template=template, condition=condition):
                    if condition:
                        self.assertIn('CI_COMMIT_REF_PROTECTED == "true"', condition)
                        self.assertIn('CI_PIPELINE_SOURCE == "push"', condition)
                        self.assertNotIn("LUNARWING_CI_FULL_VALIDATION", condition)

    def test_opencode2_exposure_verify_cannot_become_optional_or_unpinned(self):
        mutations = {
            "job allow_failure": lambda merged: merged["worker-opencode2-exposure-verify"].update(
                allow_failure=True
            ),
            "rule allow_failure": lambda merged: merged["worker-opencode2-exposure-verify"]["rules"][0].update(
                allow_failure=True
            ),
            "image": lambda merged: merged["worker-opencode2-exposure-verify"].update(
                image="docker.io/library/python:latest"
            ),
            "needs": lambda merged: merged["worker-opencode2-exposure-verify"]["needs"][0].update(
                artifacts=False
            ),
            "script": lambda merged: merged["worker-opencode2-exposure-verify"]["script"].__setitem__(
                2, "true"
            ),
            "tar artifact": lambda merged: merged["worker-opencode2-candidate"]["artifacts"]["paths"].remove(
                "opencode2-rootfs.tar"
            ),
            "promotion need": lambda merged: merged["worker-opencode2-promote"].update(needs=[]),
            "parser promotion need": lambda merged: merged["worker-opencode2-promote"]["needs"].remove(
                {"job": "worker-buildkit-parser-policy-guard", "artifacts": False}
            ),
        }
        for name, mutate in mutations.items():
            with self.subTest(name=name):
                merged = copy.deepcopy(self.merged)
                mutate(merged)
                errors = []
                config.validate_worker_publication(merged, errors)
                self.assertTrue(any("opencode2" in error for error in errors), (name, errors))

    def test_lunardepth_exposure_verify_cannot_become_optional_or_unpinned(self):
        mutations = {
            "job allow_failure": lambda merged: merged["worker-lunardepth-exposure-verify"].update(
                allow_failure=True
            ),
            "rule allow_failure": lambda merged: merged["worker-lunardepth-exposure-verify"]["rules"][0].update(
                allow_failure=True
            ),
            "rule timing": lambda merged: merged["worker-lunardepth-exposure-verify"]["rules"][0].update(
                when="manual"
            ),
            "image": lambda merged: merged["worker-lunardepth-exposure-verify"].update(
                image="docker.io/library/python:latest"
            ),
            "needs": lambda merged: merged["worker-lunardepth-exposure-verify"]["needs"][0].update(
                artifacts=False
            ),
            "script": lambda merged: merged["worker-lunardepth-exposure-verify"]["script"].__setitem__(
                2, "true"
            ),
            "tar artifact": lambda merged: merged["worker-lunardepth-candidate"]["artifacts"]["paths"].remove(
                "lunardepth-rootfs.tar"
            ),
            "promotion need": lambda merged: merged["worker-lunardepth-promote"]["needs"].remove(
                {"job": "worker-lunardepth-exposure-verify", "artifacts": False}
            ),
        }
        for name, mutate in mutations.items():
            with self.subTest(name=name):
                merged = copy.deepcopy(self.merged)
                mutate(merged)
                errors = []
                config.validate_worker_publication(merged, errors)
                self.assertTrue(any("lunardepth" in error for error in errors), (name, errors))

    def test_buildkit_parser_guard_is_required_and_pinned(self):
        for name, key, value in (
            ("missing job", None, None),
            ("image", "image", "golang:latest"),
            ("toolchain", "variables", {"GOTOOLCHAIN": "auto"}),
            ("commands", "script", ["true"]),
            ("optional", "allow_failure", True),
            ("rules", "rules", [{"when": "never"}]),
            ("job-level when", "when", "manual"),
            ("before script", "before_script", ["exit 0"]),
        ):
            with self.subTest(name=name):
                merged = copy.deepcopy(self.merged)
                if key is None:
                    merged.pop("worker-buildkit-parser-policy-guard")
                else:
                    merged["worker-buildkit-parser-policy-guard"][key] = value
                errors = []
                config.validate_test_shapes(merged, errors)
                self.assertTrue(any("buildkit-parser" in error for error in errors), errors)

    def test_ci_config_go_bootstrap_cannot_be_removed(self):
        merged = copy.deepcopy(self.merged)
        merged["ci-config"]["before_script"] = ["python3 -m pip install --no-deps PyYAML==6.0.3"]
        errors = []
        config.validate_test_shapes(merged, errors)
        self.assertIn("ci-config must run the pinned Go bootstrap before its parser fixtures", errors)

    def test_ci_config_discovery_must_stay_verbose_and_unbuffered(self):
        # WI#738: dot mode plus a block-buffered stdout left job 183172 with no
        # output for an hour, so nothing named the test that was running.
        merged = copy.deepcopy(self.merged)
        merged["ci-config"]["script"] = [
            command.replace("-u -m unittest discover -v", "-m unittest discover")
            for command in merged["ci-config"]["script"]
        ]
        errors = []
        config.validate_test_shapes(merged, errors)
        self.assertTrue(
            any("verbose, unbuffered output is what names a test" in error for error in errors),
            errors,
        )


class BuildkitParserGoVersionTests(unittest.TestCase):
    """WI#500: the parser floor, CI image and bootstrap must move together."""

    VERSION = "1.26.10"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.module = self.root / ".gitlab/go/dockerfile-parse/go.mod"
        self.bootstrap = self.root / ".gitlab/scripts/fetch-go-toolchain.py"
        for path in (self.module, self.bootstrap):
            path.parent.mkdir(parents=True, exist_ok=True)
        self.write_pins(self.VERSION)

    def write_pins(self, version):
        self.module.write_text(f"module fixture\n\ngo {version}\n", encoding="utf-8")
        self.bootstrap.write_text(f'GO_VERSION = "{version}"\n', encoding="utf-8")
        self.job = {"image": {"name": f"docker.io/library/golang:{version}-bookworm@sha256:" + "a" * 64}}

    def errors(self):
        errors = []
        with mock.patch.object(config, "ROOT", self.root):
            config.validate_buildkit_parser_go_version(self.job, errors)
        return errors

    def test_matching_pins_pass(self):
        self.assertEqual(self.errors(), [])

    def test_checked_in_pins_match(self):
        job = config.load_yaml(ROOT / ".gitlab/ci/security.yml")["worker-buildkit-parser-policy-guard"]
        errors = []
        config.validate_buildkit_parser_go_version(job, errors)
        self.assertEqual(errors, [])

    def test_module_only_drift_fails_in_both_directions(self):
        for version in ("1.26.8", "1.27.0"):
            with self.subTest(version=version):
                self.module.write_text(f"module fixture\n\ngo {version}\n", encoding="utf-8")
                self.assertTrue(any("go.mod" in error and self.VERSION in error for error in self.errors()))

    def test_bootstrap_only_drift_fails_in_both_directions(self):
        for version in ("1.26.8", "1.27.0"):
            with self.subTest(version=version):
                self.bootstrap.write_text(f'GO_VERSION = "{version}"\n', encoding="utf-8")
                self.assertTrue(any("fetch-go-toolchain.py" in error for error in self.errors()))

    def test_image_only_bump_requires_both_files_to_move(self):
        self.job["image"]["name"] = self.job["image"]["name"].replace(self.VERSION, "1.27.0")
        errors = self.errors()
        self.assertEqual(len(errors), 2, errors)
        for path in ("go.mod", "fetch-go-toolchain.py"):
            self.assertTrue(any(path in error and "1.27.0" in error for error in errors))

    def test_coordinated_future_pins_pass_the_equality_check(self):
        # The enclosing guard still requires a separately reviewed image+digest
        # update; this cross-check should not introduce a fourth version pin.
        self.write_pins("1.27.0")
        self.assertEqual(self.errors(), [])

    def test_missing_files_fail_closed(self):
        for path in (self.module, self.bootstrap):
            with self.subTest(file=path.name):
                original = path.read_text(encoding="utf-8")
                path.unlink()
                self.assertTrue(any(path.name in error for error in self.errors()))
                path.write_text(original, encoding="utf-8")

    def test_missing_malformed_and_duplicate_go_directives_fail(self):
        for declaration in (
            "", "// go 1.26.10\n", "go\n", "go 1.26\n", "go latest\n",
            "go 1.26.10 unexpected\n", "go 1.26.10\ngo 1.26.10\n",
        ):
            with self.subTest(declaration=declaration):
                self.module.write_text("module fixture\n" + declaration, encoding="utf-8")
                self.assertTrue(any("go.mod" in error for error in self.errors()))

    def test_missing_malformed_dynamic_and_duplicate_bootstrap_pins_fail(self):
        for source in (
            "", '# GO_VERSION = "1.26.10"\n', 'GO_VERSION = "1.26.10\n',
            "GO_VERSION = 12610\n", 'GO_VERSION = "1.26." + "10"\n',
            'GO_VERSION = "1.26.10"\nGO_VERSION = "1.26.10"\n',
            'GO_VERSION = "1.26.10"\nGO_VERSION += ".1"\n',
        ):
            with self.subTest(source=source):
                self.bootstrap.write_text(source, encoding="utf-8")
                self.assertTrue(any("fetch-go-toolchain.py" in error for error in self.errors()))

    def test_comments_are_ignored_and_bootstrap_is_not_executed(self):
        self.module.write_text(
            "module fixture\n// go 1.26.8\n\tgo 1.26.10 // pinned toolchain\n", encoding="utf-8"
        )
        self.bootstrap.write_text(
            '# GO_VERSION = "1.26.8"\nGO_VERSION = "1.26.10" # pinned toolchain\n'
            'raise AssertionError("the validator must not execute the bootstrap")\n',
            encoding="utf-8",
        )
        self.assertEqual(self.errors(), [])

    def test_invalid_or_unpinned_image_fails_closed(self):
        for image in (None, "golang:latest", "docker.io/library/golang:1.26.10-bookworm", {"name": 42}):
            with self.subTest(image=image):
                self.job["image"] = image
                self.assertTrue(self.errors())

    def test_main_runs_the_go_version_check(self):
        with mock.patch.object(config, "validate_buildkit_parser_go_version") as version_check:
            self.assertEqual(config.main(), 0)
        version_check.assert_called_once()


class WorkerPromotionTests(unittest.TestCase):
    """Exercise the same entry point as the five protected jobs, offline."""

    def setUp(self):
        spec = importlib.util.spec_from_file_location(
            "promote", ROOT / ".gitlab/scripts/promote-worker-image.py"
        )
        self.promotion = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.promotion)
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.addCleanup(os.chdir, pathlib.Path.cwd())
        os.chdir(directory.name)

    def promote(self, worker, pin=None, *, reject=False, lane=None, inputs=None):
        sha, upstream = "a" * 40, "b" * 40
        digest, blob = "sha256:" + "c" * 64, "sha256:" + "d" * 64
        tag = f"{sha}-12-1"
        dest = f"v2.2.5.0-rc1-{lane or worker}"
        name = f"worker-{worker}"
        image = f"registry.invalid/group/{name}:{tag}"
        pathlib.Path("worker-image.env").write_text(
            f"WORKER_CANDIDATE_TAG={tag}\nWORKER_IMAGE_DIGEST={digest}\n"
            f"WORKER_IMAGE_NAME={name}\nWORKER_IMAGE_REF={image}\n"
            f"WORKER_REBUILD_DIGEST={digest}\nWORKER_REBUILD_REF={image}-rebuild\n"
        )
        if inputs is None:
            inputs = f"source_ref  {upstream}\n"
        pathlib.Path("worker-inputs.sha256").write_text(
            f"source_sha  {sha}\n{inputs}{'e' * 64}  Dockerfile\n"
        )
        pathlib.Path("worker-sbom.cdx.json").write_text("{}")
        pathlib.Path("worker-vulnerabilities.json").write_text(
            json.dumps({"ArtifactName": f"{image}@{digest}", "Results": []})
        )
        labels = {"org.opencontainers.image.revision": sha}
        if pin is not None:
            labels["org.lunarwing.pebble.revision"] = pin
        config = {"Labels": labels, "Healthcheck": {"Test": ["CMD", "true"]},
                  "Entrypoint": ["/entrypoint"]}
        evidence = pathlib.Path("worker-image-evidence.json")
        evidence.unlink(missing_ok=True)
        env = dict(CI_COMMIT_SHA=sha, CI_COMMIT_TAG="v2.2.5.0-rc1", CI_PIPELINE_ID="12",
                   CI_COMMIT_REF_PROTECTED="true", CI_PIPELINE_SOURCE="push",
                   WORKER_PROMOTION_TAG=dest, CI_REGISTRY="registry.invalid",
                   CI_REGISTRY_USER="fixture", CI_REGISTRY_PASSWORD="fixture")
        with mock.patch.dict(os.environ, env, clear=True), \
                mock.patch.object(self.promotion, "RegistryClient") as registry:
            client = registry.return_value
            client.manifest.return_value = (
                json.dumps({"config": {"digest": blob}}).encode(),
                {"Docker-Content-Digest": digest},
            )
            client.request.return_value = json.dumps({"config": config}).encode(), {}
            if lane is not None:
                with self.assertRaisesRegex(RuntimeError, "candidate worker"):
                    self.promotion.promote()
                registry.assert_not_called()
                self.assertFalse(evidence.exists())
                return
            if reject:
                with self.assertRaisesRegex(RuntimeError, "pebble"):
                    self.promotion.promote()
                client.manifest.assert_called_once_with(tag)
                self.assertFalse(evidence.exists())
            else:
                self.promotion.promote()
                self.assertEqual(client.manifest.call_args_list, [
                    mock.call(tag), mock.call(dest, missing_ok=True)
                ])
                self.assertEqual(json.loads(evidence.read_text())["promotion_tag"], dest)
            client.request.assert_called_once_with(f"blobs/{blob}")

    def test_each_worker_reaches_the_idempotent_destination_check(self):
        for worker in ("pebble", "opencode", "opencode2", "kimi", "lunardepth"):
            with self.subTest(worker=worker):
                self.promote(worker, "b" * 40 if worker == "pebble" else None)

    def test_unverified_pebble_stops_before_destination_access(self):
        for pin in (None, "a" * 40):
            with self.subTest(pin=pin):
                self.promote("pebble", pin, reject=True)
        ref = "b" * 40
        for inputs in ("", "source_ref  \n", f"source_ref  {ref}\nsource_ref  {'a' * 40}\n"):
            with self.subTest(inputs=inputs):
                self.promote("pebble", ref, reject=True, inputs=inputs)

    def test_pebble_candidate_cannot_skip_its_pin_check_under_another_worker_tag(self):
        self.promote("pebble", lane="kimi")


class WorkerVersionPinTests(unittest.TestCase):
    """The worker pin cross-check must bind values to each worker's own case
    block (opencode and opencode2 share the OPENCODE_REF/OPENCODE_VERSION arg
    names) and must also verify the provenance source_ref, not just the
    build_args lines (WI#303 review)."""

    PEBBLE_REF = "1" * 40
    OPENCODE_REF = "2" * 40
    OPENCODE2_REF = "3" * 40
    KIMI_SOURCE_REF = "4" * 40
    KIMI_VERSION = "2.1.1"
    KIMI_TARBALL = "https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.1.1.tgz"
    KIMI_INTEGRITY = "sha512-" + "A" * 86 + "=="

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.build_script = self.root / "build-worker-image.sh"
        self.dockerfiles = {
            "PEBBLE_DOCKERFILE": self.root / "pebble.Dockerfile",
            "OPENCODE_DOCKERFILE": self.root / "opencode.Dockerfile",
            "OPENCODE2_DOCKERFILE": self.root / "opencode2.Dockerfile",
            "KIMI_DOCKERFILE": self.root / "kimi.Dockerfile",
        }
        lock = self.root / "pebble4lunarwing/upstream/Cargo.lock"
        lock.parent.mkdir(parents=True)
        lock.write_text('version = 4\n[[package]]\nname = "worker"\n', encoding="utf-8")
        lock_digest = hashlib.sha256(lock.read_bytes()).hexdigest()
        self.write_pebble_dockerfile(lock_digest=lock_digest)
        models = self.root / "opencode4lunarwing/models-dev/api.json"
        models.parent.mkdir(parents=True)
        self.write_models_snapshot('{\n "fixture": true\n}\n')
        self.write_opencode_dockerfile()
        self.dockerfiles["OPENCODE2_DOCKERFILE"].write_text(
            f"ARG OPENCODE_VERSION=v2.1.2\nARG OPENCODE_REF={self.OPENCODE2_REF}\n",
            encoding="utf-8",
        )
        self.write_kimi_dockerfile()
        kimi_lock = self.root / "kimi-cli/package-lock.json"
        kimi_lock.parent.mkdir(parents=True)
        self.write_kimi_lock()
        self.kimi_lock = kimi_lock
        # WI#1190: the reviewed version -> commit map and the in-image gate.
        self.kimi_map = self.root / "kimi-cli/source-ref.json"
        self.write_kimi_map()
        self.kimi_gate = self.root / "kimi-cli/verify-source-ref.mjs"
        self.kimi_gate.write_text("// fixture gate\n", encoding="utf-8")
        # HN-7 fixtures: the DEBIAN_SNAPSHOT build-override guard also reads
        # the mt-admin tenant build script and the harness compose file.
        mt_admin_build = self.root / "ic/scripts/mt-admin-lib/05-tenant-build.sh"
        mt_admin_build.parent.mkdir(parents=True)
        mt_admin_build.write_text("# tenant image builds\n", encoding="utf-8")
        harness_compose = self.root / "tests/docker-compose.test.yml"
        harness_compose.parent.mkdir(parents=True)
        harness_compose.write_text("services: {}\n", encoding="utf-8")
        # IF-3 fixture: the kimi worker's own compose file is the fourth
        # guarded build entrypoint (MR !1665 review).
        kimi_compose = self.root / "kimicode4lunarwing/docker-compose.yml"
        kimi_compose.parent.mkdir(parents=True)
        kimi_compose.write_text("services: {}\n", encoding="utf-8")
        self.write_build_script(
            pebble_ref=self.PEBBLE_REF,
            opencode_ref=self.OPENCODE_REF,
            opencode2_ref=self.OPENCODE2_REF,
            opencode2_version="v2.1.2",
            kimi_version=self.KIMI_VERSION,
        )

    def write_pebble_dockerfile(self, lock_digest, ref=None, runtime_steps=None):
        """WI#1200: pebble's runtime stage must re-declare PEBBLE_REF and
        stamp it into the image, mirroring the shipped layout — a global ARG
        plus a builder stage, and a runtime stage with the re-declaration,
        the label and the ENV read."""
        ref = ref or self.PEBBLE_REF
        if runtime_steps is None:
            runtime_steps = (
                "ARG PEBBLE_REF\n"
                'LABEL org.opencontainers.image.revision="${SOURCE_REVISION}" '
                'org.lunarwing.pebble.revision="${PEBBLE_REF}"\n'
                'ENV PEBBLE_IMAGE_REF="${PEBBLE_REF}"\n'
            )
        body = (
            f"FROM base AS builder\n"
            "ARG PEBBLE_REF\n"
            'RUN test "$(git rev-parse HEAD)" = "${PEBBLE_REF}"\n'
            f"FROM base AS runtime\n{runtime_steps}"
        )
        self.dockerfiles["PEBBLE_DOCKERFILE"].write_text(
            f"ARG PEBBLE_REF={ref}\nARG PEBBLE_LOCK_SHA256={lock_digest}\n{body}",
            encoding="utf-8",
        )

    def write_kimi_dockerfile(self, version=None, source_ref=None, stages=None):
        """WI#1190: the kimi pin must be a real build input, so the fixture
        mirrors the shipped layout — a global ARG plus a re-declaration, a
        read, the gate and the label in each stage."""
        version = version or self.KIMI_VERSION
        source_ref = source_ref or self.KIMI_SOURCE_REF
        if stages is None:
            stages = (
                ("builder", f"ARG KIMI_CODE_VERSION\nARG KIMI_SOURCE_REF\n"
                 "RUN --network=none KIMI_SOURCE_REF=\"${KIMI_SOURCE_REF}\" "
                 "node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli\n"),
                ("runtime", "ARG KIMI_SOURCE_REF\n"
                 "LABEL org.opencontainers.image.kimi-source-ref=\"${KIMI_SOURCE_REF}\"\n"
                 "RUN --network=none KIMI_SOURCE_REF=\"${KIMI_SOURCE_REF}\" "
                 "node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli\n"),
            )
        body = "".join(f"FROM base AS {name}\n{steps}" for name, steps in stages)
        self.dockerfiles["KIMI_DOCKERFILE"].write_text(
            f"ARG KIMI_CODE_VERSION={version}\nARG KIMI_SOURCE_REF={source_ref}\n{body}",
            encoding="utf-8",
        )

    def write_kimi_lock(self, version=None, tarball=None, integrity=None):
        version = version or self.KIMI_VERSION
        (self.root / "kimi-cli/package-lock.json").write_text(
            json.dumps({
                "packages": {
                    "": {"dependencies": {"@moonshot-ai/kimi-code": version}},
                    "node_modules/@moonshot-ai/kimi-code": {
                        "version": version,
                        "resolved": tarball or self.KIMI_TARBALL,
                        "integrity": integrity or self.KIMI_INTEGRITY,
                    },
                },
            }),
            encoding="utf-8",
        )

    def write_kimi_map(self, version=None, source_ref=None, tarball=None, integrity=None, text=None):
        if text is not None:
            self.kimi_map.write_text(text, encoding="utf-8")
            return
        version = version or self.KIMI_VERSION
        self.kimi_map.write_text(
            json.dumps({
                "package": "@moonshot-ai/kimi-code",
                "releases": {
                    version: {
                        "source_ref": source_ref or self.KIMI_SOURCE_REF,
                        "tarball": tarball or self.KIMI_TARBALL,
                        "integrity": integrity or self.KIMI_INTEGRITY,
                    },
                },
            }, indent=1) + "\n",
            encoding="utf-8",
        )

    def write_build_script(self, *, pebble_ref, opencode_ref, opencode2_ref, opencode2_version, kimi_version):
        self.build_script.write_text(
            "case \"$1\" in\n"
            "    pebble)\n"
            f"        source_ref={pebble_ref}\n"
            f"        build_args=\"PEBBLE_REF={pebble_ref}\n"
            "SOURCE_REVISION=$CI_COMMIT_SHA\"\n"
            "        ;;\n"
            "    opencode)\n"
            f"        source_ref={opencode_ref}\n"
            "        build_args=\"OPENCODE_VERSION=v1.18.25\n"
            f"OPENCODE_REF={opencode_ref}\n"
            "SOURCE_REVISION=$CI_COMMIT_SHA\"\n"
            "        ;;\n"
            "    opencode2)\n"
            f"        source_ref={opencode2_ref}\n"
            f"        build_args=\"OPENCODE_VERSION={opencode2_version}\n"
            f"OPENCODE_REF={opencode2_ref}\n"
            "SOURCE_REVISION=$CI_COMMIT_SHA\"\n"
            "        ;;\n"
            "    kimi)\n"
            f"        source_ref={self.KIMI_SOURCE_REF}\n"
            f"        build_args=\"KIMI_CODE_VERSION={kimi_version}\n"
            f"KIMI_SOURCE_REF={self.KIMI_SOURCE_REF}\n"
            "SOURCE_REVISION=$CI_COMMIT_SHA\"\n"
            "        ;;\n"
            "esac\n",
            encoding="utf-8",
        )

    def errors(self):
        errors = []
        with mock.patch.multiple(
            config,
            WORKER_BUILD_SCRIPT=self.build_script,
            KIMI_CLI_LOCK=self.kimi_lock,
            KIMI_SOURCE_REF_MAP=self.kimi_map,
            KIMI_SOURCE_REF_GATE=self.kimi_gate,
            ROOT=self.root,
            **self.dockerfiles,
        ):
            config.validate_worker_versions(errors)
        return errors

    def test_consistent_pins_pass(self):
        self.assertEqual(self.errors(), [])

    def write_models_snapshot(self, text, pin=True):
        """Write the fixture snapshot; pin=True also re-pins the ARG so a
        test sees only the error it is about."""
        models = self.root / "opencode4lunarwing/models-dev/api.json"
        models.write_text(text, encoding="utf-8")
        if pin:
            self.models_digest = hashlib.sha256(models.read_bytes()).hexdigest()

    def write_opencode_dockerfile(self, tail=None, builder="FROM base AS builder"):
        steps = "\n".join(config.OPENCODE_MODELS_DEV_BUILD_STEPS if tail is None else tail)
        self.dockerfiles["OPENCODE_DOCKERFILE"].write_text(
            f"ARG OPENCODE_VERSION=v1.18.25\nARG OPENCODE_REF={self.OPENCODE_REF}\n"
            f"ARG MODELS_DEV_SNAPSHOT_SHA256={self.models_digest}\n"
            f"{builder}\nRUN bun install --frozen-lockfile\n{steps}\n"
            "FROM base AS runtime\nCOPY --from=builder /out/bin/opencode /usr/local/bin/opencode\n",
            encoding="utf-8",
        )

    def test_models_dev_snapshot_drift_is_caught(self):
        # WI#467: a refreshed snapshot without the Dockerfile ARG pin (or a
        # stale ARG after refresh) must fail the offline check, not only the
        # protected candidate build.
        self.write_models_snapshot('{\n "fixture": "refreshed"\n}\n', pin=False)
        self.assertEqual(
            self.errors(),
            ["opencode4lunarwing/models-dev/api.json differs from the Dockerfile's reviewed SHA256"],
        )

    def test_models_dev_snapshot_must_be_strict_pretty_json(self):
        # WI#467 NK-3: the snapshot is compiled in as code (a Bun define), so
        # it must be strict JSON, and it is committed pretty-printed so each
        # refresh is reviewable line by line.
        cases = (
            ('{\n "a": 1,\n "a": 2\n}\n', "is not strict JSON: duplicate key 'a'"),
            ('{\n "a": NaN\n}\n', "is not strict JSON: non-standard JSON constant NaN"),
            ('{\n "a": Infinity\n}\n', "is not strict JSON: non-standard JSON constant Infinity"),
            ('{"a": 1,\n', "is not strict JSON"),
            ('[\n 1\n]\n', "must be a non-empty JSON object"),
            ('{}\n', "must be a non-empty JSON object"),
            ('{"a": 1}\n', "must be committed pretty-printed"),
            ('{\n  "a": 1\n}\n', "must be committed pretty-printed"),
            ('{\n "a": 1\n}', "must be committed pretty-printed"),
            ('{\n "a": "\\u00e9"\n}\n', "must be committed pretty-printed"),
        )
        for text, expected in cases:
            with self.subTest(text=text):
                self.write_models_snapshot(text)
                self.write_opencode_dockerfile()
                errors = self.errors()
                self.assertEqual(len(errors), 1, errors)
                self.assertIn(expected, errors[0])

    def test_models_dev_build_steps_are_pinned(self):
        # WI#467 NK-2: every way of dropping the snapshot inputs, the loopback
        # models URL or the guard, or of rebuilding after the pinned step,
        # fails the offline check.
        steps = list(config.OPENCODE_MODELS_DEV_BUILD_STEPS)
        build = steps[3]
        mutants = {
            "no snapshot env": build.replace("MODELS_DEV_API_JSON=/build/models-dev-api.json ", ""),
            "no loopback url": build.replace(" OPENCODE_MODELS_URL=http://127.0.0.1:9", ""),
            "no guard": build.replace(
                " python3 /build/check_models_dev_snapshot.py script/generate.ts /build/models-dev-api.json;", ""),
            "guard without snapshot": build.replace(" /build/models-dev-api.json;", ";", 1),
            "live url": build.replace("http://127.0.0.1:9", "https://models.dev"),
            "no hash check": build.replace("[ \"$actual\" = ", "[ \"$actual\" != ", 1),
        }
        for name, mutant in mutants.items():
            with self.subTest(mutant=name):
                self.assertNotEqual(mutant, build)
                self.write_opencode_dockerfile(steps[:3] + [mutant] + steps[4:])
                self.assertEqual(len(self.errors()), 1)
        layouts = {
            "later rebuild": steps + ["RUN bun run build -- --single"],
            "later lower-case rebuild": steps + ["run bun run build -- --single"],
            "dropped extract": steps[:4],
            "swapped copy": [steps[0], steps[2], steps[1], *steps[3:]],
            "duplicated workdir": [steps[0], *steps],
        }
        for name, tail in layouts.items():
            with self.subTest(layout=name):
                self.write_opencode_dockerfile(tail)
                self.assertEqual(len(self.errors()), 1)
        with self.subTest(layout="runtime stage"):
            self.write_opencode_dockerfile(builder="FROM base AS prep")
            self.assertEqual(len(self.errors()), 1)

    def test_models_dev_build_steps_match_the_real_dockerfile_layout(self):
        # The pin compares logical instructions, so the committed multi-line
        # RUN with comments and continuations must normalise to the tuple.
        real = config.OPENCODE_DOCKERFILE.read_text(encoding="utf-8")
        self.assertEqual(config.opencode_models_dev_build_errors(real), [])
        commented = real.replace(
            "    }; \\\n", "    }; \\\n    # a comment line inside the continuation\n", 1
        )
        self.assertNotEqual(commented, real)
        self.assertEqual(config.opencode_models_dev_build_errors(commented), [])

    def test_cross_lane_ref_swap_is_caught(self):
        # opencode2's build_args REF swapped to the v1 lane's SHA: a
        # whole-script search would still find a match in the opencode block.
        self.write_build_script(
            pebble_ref=self.PEBBLE_REF,
            opencode_ref=self.OPENCODE_REF,
            opencode2_ref=self.OPENCODE_REF,
            opencode2_version="v2.1.2",
            kimi_version="2.1.1",
        )
        self.assertTrue(any("opencode2" in error for error in self.errors()))

    def test_stale_source_ref_is_caught(self):
        # The build_args match the Dockerfile but the provenance source_ref
        # still points at the previous pin.
        self.write_build_script(
            pebble_ref=self.PEBBLE_REF,
            opencode_ref=self.OPENCODE_REF,
            opencode2_ref=self.OPENCODE2_REF,
            opencode2_version="v2.1.2",
            kimi_version="2.1.1",
        )
        text = self.build_script.read_text(encoding="utf-8").replace(
            f"        source_ref={self.OPENCODE2_REF}", f"        source_ref={self.OPENCODE_REF}"
        )
        self.build_script.write_text(text, encoding="utf-8")
        errors = self.errors()
        self.assertTrue(any("source_ref" in error and "opencode2" in error for error in errors))

    def test_missing_worker_block_is_caught(self):
        text = self.build_script.read_text(encoding="utf-8")
        start = text.index("    kimi)\n")
        end = text.index("        ;;\n", start) + len("        ;;\n")
        self.build_script.write_text(text[:start] + text[end:], encoding="utf-8")
        self.assertTrue(any("kimi" in error for error in self.errors()))

    def test_kimi_source_ref_must_be_a_commit(self):
        # WI#1159: the kimi lane installs an npm tarball, so its pin is the
        # commit the tarball was published from, not the npm version.
        self.write_kimi_dockerfile(source_ref="2.1.1")
        errors = self.errors()
        self.assertTrue(any("KIMI_SOURCE_REF must pin a full 40-hex-char commit" in e for e in errors))

    def test_kimi_source_ref_drift_is_caught(self):
        # The provenance source_ref still points at the previous commit.
        text = self.build_script.read_text(encoding="utf-8").replace(
            f"        source_ref={self.KIMI_SOURCE_REF}", f"        source_ref={self.PEBBLE_REF}"
        )
        self.build_script.write_text(text, encoding="utf-8")
        errors = self.errors()
        self.assertTrue(any("source_ref" in error and "kimi" in error for error in errors))

    # WI#1190: the version-to-commit tie the three shape checks above cannot
    # see. Case A is a version bump that forgot the pin, case B a pin naming
    # another project's commit; both passed every gate before the map.

    def bump_kimi_version(self, version):
        """The documented bump: Dockerfile ARG, build script and lockfile move
        together, KIMI_SOURCE_REF stays where it was."""
        self.write_kimi_dockerfile(version=version)
        self.write_kimi_lock(version=version, tarball=self.KIMI_TARBALL.replace("2.1.1", version))
        self.write_build_script(
            pebble_ref=self.PEBBLE_REF,
            opencode_ref=self.OPENCODE_REF,
            opencode2_ref=self.OPENCODE2_REF,
            opencode2_version="v2.1.2",
            kimi_version=version,
        )

    def test_kimi_version_bump_without_moving_the_pin_is_caught(self):
        # Case A: every surface agrees on 2.9.1 and the pin is still the
        # 2.1.1 commit, so no shape check can see the stale pair.
        self.bump_kimi_version("2.9.1")
        errors = self.errors()
        self.assertTrue(
            any("source-ref.json has no reviewed entry" in error for error in errors), errors
        )

    def test_kimi_version_bump_with_a_reviewed_entry_must_move_the_pin(self):
        # Case A with the map updated: the reviewer recorded the commit 2.9.1
        # was published from, but the Dockerfile pin still names the previous
        # one, so the pin and the reviewed record disagree.
        self.bump_kimi_version("2.9.1")
        self.write_kimi_map(
            version="2.9.1",
            source_ref="5" * 40,
            tarball=self.KIMI_TARBALL.replace("2.1.1", "2.9.1"),
        )
        errors = self.errors()
        self.assertEqual(
            [error for error in errors if "records 2.9.1 at" in error],
            [
                "kimicode4lunarwing/kimi-cli/source-ref.json records 2.9.1 at "
                f"{'5' * 40!r}, but the Dockerfile pins KIMI_SOURCE_REF {self.KIMI_SOURCE_REF!r}"
            ],
        )

    def test_kimi_unrelated_commit_is_caught(self):
        # Case B: the pin is a well-formed commit belonging to another lane,
        # substituted in the Dockerfile and the build script, so every shape
        # check passes. The reviewed map still names the real commit.
        unrelated = self.OPENCODE2_REF
        self.write_kimi_dockerfile(source_ref=unrelated)
        text = self.build_script.read_text(encoding="utf-8").replace(
            self.KIMI_SOURCE_REF, unrelated
        )
        self.build_script.write_text(text, encoding="utf-8")
        errors = self.errors()
        self.assertTrue(
            any("records 2.1.1 at" in error and unrelated in error for error in errors), errors
        )

    def test_kimi_map_must_cover_the_installed_tarball_and_integrity(self):
        # A map entry that matches the version and commit but reviews a
        # different tarball or digest leaves the installed package unchecked.
        for field, value in (
            ("tarball", "https://registry.npmjs.org/@moonshot-ai/kimi-code/-/kimi-code-2.1.1-evil.tgz"),
            ("integrity", "sha512-" + "B" * 86 + "=="),
        ):
            with self.subTest(field=field):
                self.write_kimi_map(**{field: value})
                errors = self.errors()
                self.assertTrue(
                    any("differs from the reviewed" in error for error in errors), errors
                )

    def test_kimi_lockfile_installed_entry_must_match_the_version(self):
        # The root dependency and the installed entry disagree: npm installs
        # the installed entry, so it is the one that must be reviewed.
        lock = json.loads(self.kimi_lock.read_text(encoding="utf-8"))
        lock["packages"]["node_modules/@moonshot-ai/kimi-code"]["version"] = "2.9.9"
        self.kimi_lock.write_text(json.dumps(lock), encoding="utf-8")
        errors = self.errors()
        self.assertTrue(any("installs @moonshot-ai/kimi-code" in error for error in errors), errors)

    def test_kimi_map_must_be_strict_pretty_json(self):
        # Same canonical layout as the models.dev snapshot, so every refresh
        # diffs line by line.
        release = {"source_ref": self.KIMI_SOURCE_REF, "tarball": self.KIMI_TARBALL,
                   "integrity": self.KIMI_INTEGRITY}
        cases = (
            (
                '{"package": "@moonshot-ai/kimi-code", "package": "x", '
                f'"releases": {{"2.1.1": {json.dumps(release)}}}}}\n',
                "is not strict JSON: duplicate key 'package'",
            ),
            (
                '{"package": "@moonshot-ai/kimi-code", '
                f'"releases": {{"2.1.1": {json.dumps(release)}}}}}\n',
                "must be committed pretty-printed",
            ),
            (
                json.dumps({"package": "@moonshot-ai/kimi-code", "releases": {}}, indent=1) + "\n",
                "must carry a non-empty releases object",
            ),
        )
        for text, expected in cases:
            with self.subTest(text=text):
                self.write_kimi_map(text=text)
                errors = self.errors()
                self.assertEqual(len(errors), 1, errors)
                self.assertIn(expected, errors[0])

    def test_kimi_map_must_name_the_reviewed_package(self):
        self.write_kimi_map(text=json.dumps({"package": "evil", "releases": {}}, indent=1) + "\n")
        errors = self.errors()
        self.assertTrue(any("must map '@moonshot-ai/kimi-code'" in error for error in errors), errors)

    def test_kimi_map_reviewed_fields_must_be_well_formed(self):
        # The map's own fields must have the shapes npm actually publishes:
        # a registry tarball and a sha512 subresource-integrity digest.
        for field, value in (
            ("tarball", "http://evil.example/kimi-code-2.1.1.tgz"),
            ("integrity", "sha512-notbase64"),
        ):
            with self.subTest(field=field):
                self.write_kimi_map(**{field: value})
                self.write_kimi_lock(**{field: value})
                errors = self.errors()
                self.assertTrue(
                    any(f"has a malformed {field}" in error for error in errors), errors
                )

    def test_kimi_map_release_must_pin_a_commit(self):
        self.write_kimi_map(text=json.dumps({
            "package": "@moonshot-ai/kimi-code",
            "releases": {"2.1.1": {"source_ref": "2.1.1"}},
        }, indent=1) + "\n")
        errors = self.errors()
        self.assertTrue(any("must pin a full 40-hex commit" in error for error in errors), errors)

    def test_kimi_map_missing_fails_closed(self):
        self.kimi_map.unlink()
        errors = self.errors()
        self.assertTrue(any("source-ref.json missing" in error for error in errors), errors)

    # WI#1190: the ARG must reach a build stage. A global ARG declared before
    # the first FROM is invisible to every stage that does not re-declare it.

    def test_kimi_global_only_arg_is_caught(self):
        # The original defect: declared once, before the first FROM.
        self.write_kimi_dockerfile(stages=(
            ("builder", "RUN npm ci\n"),
            ("runtime", "RUN npm ci\n"),
        ))
        errors = self.errors()
        self.assertEqual(
            [error for error in errors if "must re-declare" in error], [
                "kimicode4lunarwing/Dockerfile builder stage must re-declare ARG KIMI_SOURCE_REF; "
                "a global ARG is invisible to a stage",
                "kimicode4lunarwing/Dockerfile runtime stage must re-declare ARG KIMI_SOURCE_REF; "
                "a global ARG is invisible to a stage",
            ],
        )

    def test_kimi_redeclared_but_unread_arg_is_caught(self):
        # Re-declaring without reading it leaves --build-arg inert.
        self.write_kimi_dockerfile(stages=(
            ("builder", "ARG KIMI_SOURCE_REF\nRUN npm ci\n"),
            ("runtime", "ARG KIMI_SOURCE_REF\n"
             "LABEL org.opencontainers.image.kimi-source-ref=\"${KIMI_SOURCE_REF}\"\n"
             "RUN --network=none KIMI_SOURCE_REF=\"${KIMI_SOURCE_REF}\" "
             "node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli\n"),
        ))
        errors = self.errors()
        self.assertTrue(
            any("builder stage declares ARG KIMI_SOURCE_REF but never reads it" in error
                for error in errors),
            errors,
        )

    def test_kimi_stage_must_not_override_the_reviewed_pin(self):
        # A stage default would be the value that stage actually builds with,
        # detaching it from the reviewed global declaration.
        self.write_kimi_dockerfile(stages=(
            ("builder", f"ARG KIMI_SOURCE_REF={self.PEBBLE_REF}\n"
             "RUN --network=none KIMI_SOURCE_REF=\"${KIMI_SOURCE_REF}\" "
             "node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli\n"),
            ("runtime", "ARG KIMI_SOURCE_REF\n"
             "LABEL org.opencontainers.image.kimi-source-ref=\"${KIMI_SOURCE_REF}\"\n"
             "RUN --network=none KIMI_SOURCE_REF=\"${KIMI_SOURCE_REF}\" "
             "node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli\n"),
        ))
        errors = self.errors()
        self.assertTrue(any("overrides the reviewed KIMI_SOURCE_REF" in error for error in errors), errors)

    def test_kimi_arg_must_precede_both_the_label_and_the_gate(self):
        gate = "RUN --network=none node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli\n"
        label = 'LABEL org.opencontainers.image.kimi-source-ref="${KIMI_SOURCE_REF}"\n'
        arg = "ARG KIMI_SOURCE_REF\n"
        for stage, builder, runtime in (
            ("runtime", arg + gate, label + arg + gate),
            ("builder", gate + arg, arg + label + gate),
        ):
            with self.subTest(stage=stage):
                self.write_kimi_dockerfile(stages=(("builder", builder), ("runtime", runtime)))
                errors = self.errors()
                self.assertTrue(any(f"{stage} stage" in e and "before its first use" in e
                                    for e in errors), errors)

    def test_kimi_runtime_label_is_required(self):
        self.write_kimi_dockerfile(stages=(
            ("builder", "ARG KIMI_SOURCE_REF\n"
             "RUN --network=none KIMI_SOURCE_REF=\"${KIMI_SOURCE_REF}\" "
             "node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli\n"),
            ("runtime", "ARG KIMI_SOURCE_REF\n"
             "RUN --network=none KIMI_SOURCE_REF=\"${KIMI_SOURCE_REF}\" "
             "node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli\n"),
        ))
        errors = self.errors()
        self.assertTrue(
            any("must label the image org.opencontainers.image.kimi-source-ref" in error
                for error in errors),
            errors,
        )

    def test_kimi_gate_is_required_in_both_stages(self):
        for stage in ("builder", "runtime"):
            with self.subTest(stage=stage):
                stages = []
                for name in ("builder", "runtime"):
                    steps = "ARG KIMI_SOURCE_REF\n"
                    if name == "runtime":
                        steps += "LABEL org.opencontainers.image.kimi-source-ref=\"${KIMI_SOURCE_REF}\"\n"
                    if name != stage:
                        steps += ("RUN --network=none KIMI_SOURCE_REF=\"${KIMI_SOURCE_REF}\" "
                                  "node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli\n")
                    stages.append((name, steps))
                self.write_kimi_dockerfile(stages=tuple(stages))
                errors = self.errors()
                self.assertTrue(
                    any(f"{stage} stage must run" in error and "--network=none" in error
                        for error in errors),
                    errors,
                )

    def test_kimi_gate_missing_fails_closed(self):
        self.kimi_gate.unlink()
        errors = self.errors()
        self.assertTrue(any("verify-source-ref.mjs is missing" in error for error in errors), errors)

    def test_shipped_kimi_dockerfile_satisfies_the_pin_checks(self):
        # The fixtures above are synthetic; this binds them to the real file
        # so the shipped Dockerfile cannot drift away from them.
        real = config.KIMI_DOCKERFILE.read_text(encoding="utf-8")
        self.assertEqual(config.kimi_source_ref_stage_errors(real), [])
        self.assertEqual(config.kimi_source_ref_label_errors(real), [])
        self.assertEqual(config.kimi_source_ref_gate_errors(real), [])

    def test_shipped_kimi_map_satisfies_the_tie_check(self):
        version = config.extract_arg_default(
            config.KIMI_DOCKERFILE.read_text(encoding="utf-8"), "KIMI_CODE_VERSION"
        )
        source_ref = config.extract_arg_default(
            config.KIMI_DOCKERFILE.read_text(encoding="utf-8"), "KIMI_SOURCE_REF"
        )
        self.assertEqual(config.kimi_source_ref_map_errors(version, source_ref), [])

    # WI#1200: pebble was the only lane whose runtime stage never re-declared
    # its upstream pin, so the shipped image carried no recoverable commit.

    def test_pebble_runtime_label_is_required(self):
        # The label is the in-image provenance record; without it the pin
        # exists only in CI-side artifacts that expire.
        lock = self.root / "pebble4lunarwing/upstream/Cargo.lock"
        digest = hashlib.sha256(lock.read_bytes()).hexdigest()
        self.write_pebble_dockerfile(
            lock_digest=digest,
            runtime_steps=(
                "ARG PEBBLE_REF\n"
                'ENV PEBBLE_IMAGE_REF="${PEBBLE_REF}"\n'
            ),
        )
        errors = self.errors()
        self.assertTrue(
            any("must label the image org.lunarwing.pebble.revision" in error
                for error in errors),
            errors,
        )

    def test_pebble_runtime_label_is_exact_and_unique(self):
        text = config.PEBBLE_DOCKERFILE.read_text(encoding="utf-8")
        key = "org.lunarwing.pebble.revision"
        for bad in (text.replace(key, f"x.{key}"), text + f'\nLABEL {key}="stale"\n'):
            self.assertTrue(config.pebble_source_ref_label_errors(bad))

    def test_pebble_global_only_arg_is_caught(self):
        # The original defect shape: the runtime stage never re-declares the
        # global ARG, so a stage-level reader sees an empty value.
        lock = self.root / "pebble4lunarwing/upstream/Cargo.lock"
        digest = hashlib.sha256(lock.read_bytes()).hexdigest()
        self.write_pebble_dockerfile(lock_digest=digest, runtime_steps="RUN true\n")
        errors = self.errors()
        self.assertTrue(
            any("pebble4lunarwing/Dockerfile runtime stage must re-declare "
                "ARG PEBBLE_REF" in error for error in errors),
            errors,
        )

    def test_pebble_redeclared_but_unread_arg_is_caught(self):
        # Re-declaring without reading it stamps nothing into the image.
        lock = self.root / "pebble4lunarwing/upstream/Cargo.lock"
        digest = hashlib.sha256(lock.read_bytes()).hexdigest()
        self.write_pebble_dockerfile(lock_digest=digest, runtime_steps="ARG PEBBLE_REF\nRUN true\n")
        errors = self.errors()
        self.assertTrue(
            any("runtime stage declares ARG PEBBLE_REF but never reads it" in error
                for error in errors),
            errors,
        )

    def test_pebble_runtime_stage_must_not_override_the_reviewed_pin(self):
        lock = self.root / "pebble4lunarwing/upstream/Cargo.lock"
        digest = hashlib.sha256(lock.read_bytes()).hexdigest()
        self.write_pebble_dockerfile(
            lock_digest=digest,
            runtime_steps=(
                f"ARG PEBBLE_REF={'2' * 40}\n"
                'LABEL org.lunarwing.pebble.revision="${PEBBLE_REF}"\n'
            ),
        )
        errors = self.errors()
        self.assertTrue(
            any("overrides the reviewed PEBBLE_REF" in error for error in errors),
            errors,
        )

    def test_shipped_pebble_dockerfile_satisfies_the_provenance_checks(self):
        # The fixtures above are synthetic; this binds them to the real file
        # so the shipped Dockerfile cannot drift away from them.
        real = config.PEBBLE_DOCKERFILE.read_text(encoding="utf-8")
        self.assertEqual(config.pebble_source_ref_stage_errors(real), [])
        self.assertEqual(config.pebble_source_ref_label_errors(real), [])

    def test_kimi_block_must_not_pass_debian_snapshot(self):
        # MR !1627 review HE-7: a DEBIAN_SNAPSHOT build-arg would override
        # the Dockerfile default at build time and silently detach the
        # CI_DEBIAN_SNAPSHOT tie from what the image really builds with.
        text = self.build_script.read_text(encoding="utf-8")
        self.build_script.write_text(
            text.replace(
                '        build_args="KIMI_CODE_VERSION=2.1.1\n',
                '        build_args="KIMI_CODE_VERSION=2.1.1\nDEBIAN_SNAPSHOT=20260906T000000Z\n',
            ),
            encoding="utf-8",
        )
        self.assertTrue(any("DEBIAN_SNAPSHOT" in error for error in self.errors()))

    def test_snapshot_token_outside_the_kimi_block_is_caught(self):
        # MR !1644 review HN-7: the guard covered one block of one file — a
        # build-arg in the shared post-case build_args or inside
        # build_image() passed unseen; the whole file is now guarded.
        text = self.build_script.read_text(encoding="utf-8")
        self.build_script.write_text(
            text + '    build_args="$build_args\nDEBIAN_SNAPSHOT=20260906T000000Z"\n',
            encoding="utf-8",
        )
        self.assertTrue(any("DEBIAN_SNAPSHOT" in error for error in self.errors()))

    def test_snapshot_token_in_mt_admin_build_is_caught(self):
        # HN-7: mt-admin builds the tenant worker images too, so its build
        # script is guarded the same way.
        path = self.root / "ic/scripts/mt-admin-lib/05-tenant-build.sh"
        path.write_text(
            'podman build --build-arg DEBIAN_SNAPSHOT=20260906T000000Z kimi\n',
            encoding="utf-8",
        )
        self.assertTrue(any("05-tenant-build.sh" in error for error in self.errors()))

    def test_snapshot_token_in_harness_compose_is_caught(self):
        # HN-7: the harness compose file is the third build entrypoint.
        path = self.root / "tests/docker-compose.test.yml"
        path.write_text(
            "services:\n  kimi:\n    build:\n      args:\n        DEBIAN_SNAPSHOT: x\n",
            encoding="utf-8",
        )
        self.assertTrue(any("docker-compose.test.yml" in error for error in self.errors()))

    def test_snapshot_token_in_kimi_compose_is_caught(self):
        # MR !1665 review IF-3 (P8): the kimi worker's own docker-compose.yml
        # builds the image with build.args — a DEBIAN_SNAPSHOT entry there is
        # the same build-time override the HN-7 guard exists to refuse.
        path = self.root / "kimicode4lunarwing/docker-compose.yml"
        path.write_text(
            "services:\n  lunarwing-worker:\n    build:\n      args:\n"
            "        DEBIAN_SNAPSHOT: 20200101T000000Z\n",
            encoding="utf-8",
        )
        self.assertTrue(any("kimicode4lunarwing/docker-compose.yml" in error for error in self.errors()))

    def test_missing_build_entrypoint_fails_closed(self):
        # HN-7: a vanished build entrypoint must error, not skip the guard.
        (self.root / "ic/scripts/mt-admin-lib/05-tenant-build.sh").unlink()
        self.assertTrue(any("05-tenant-build.sh missing" in error for error in self.errors()))



class ModelsDevSnapshotGuardTests(unittest.TestCase):
    """WI#467: the build-time guard (opencode4lunarwing/scripts/
    check_models_dev_snapshot.py) fails the image build when the pinned
    upstream generate.ts stops reading either snapshot env var, or when the
    snapshot is not strict JSON."""

    GUARD = pathlib.Path(__file__).resolve().parents[2] / "opencode4lunarwing/scripts/check_models_dev_snapshot.py"
    GENERATE = (
        'const modelsUrl = process.env.OPENCODE_MODELS_URL || "https://models.dev"\n'
        "export const modelsData = process.env.MODELS_DEV_API_JSON\n"
        "  ? await Bun.file(process.env.MODELS_DEV_API_JSON).text()\n"
        "  : await fetch(`${modelsUrl}/api.json`).then((x) => x.text())\n"
    )

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)

    def run_guard(self, generate, snapshot):
        generate_path = self.root / "generate.ts"
        snapshot_path = self.root / "api.json"
        generate_path.write_text(generate, encoding="utf-8")
        snapshot_path.write_text(snapshot, encoding="utf-8")
        return subprocess.run(
            [sys.executable, "-I", str(self.GUARD), str(generate_path), str(snapshot_path)],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_upstream_shape_and_strict_snapshot_pass(self):
        result = self.run_guard(self.GENERATE, '{\n "openai": {}\n}\n')
        self.assertEqual((result.returncode, result.stderr), (0, ""))

    def test_dropped_env_reads_fail(self):
        for fragment in ("process.env.OPENCODE_MODELS_URL", "process.env.MODELS_DEV_API_JSON"):
            with self.subTest(fragment=fragment):
                result = self.run_guard(self.GENERATE.replace(fragment, "undefined"), '{"openai": {}}')
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(fragment, result.stderr)

    def test_non_strict_snapshot_fails(self):
        for snapshot in ('{"a": 1, "a": 2}', '{"a": NaN}', '{"a": -Infinity}', "[1]", "{}", "{", ""):
            with self.subTest(snapshot=snapshot):
                result = self.run_guard(self.GENERATE, snapshot)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("models.dev snapshot", result.stderr)

    def test_usage_requires_both_paths(self):
        result = subprocess.run(
            [sys.executable, "-I", str(self.GUARD), "generate.ts"], capture_output=True, text=True, check=False
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("usage:", result.stderr)

class WorkerInputManifestTests(unittest.TestCase):
    """Item 35 / !2057 RT-4: the kimi manifest must cover every build-read
    input (CY-4 precedent — the builder stage compiles and executes every
    scripts/*.ts and the in-build test gate reads entrypoint.sh, hooks/ and
    config/), and every listed entry in every lane must be a safe relative
    path that exists under the repo root, so a stale or escaping entry fails
    at ci-config time instead of the manual protected candidate build. OpenCode
    manifests must include literal builder COPY scripts/<file> inputs too."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.kimi_files = sorted(config.KIMI_BUILD_INPUT_CORE) + [
            "kimicode4lunarwing/scripts/lunarwing_bridge.ts",
            "kimicode4lunarwing/scripts/lunarwing_bridge_test.ts",
        ]
        for relative in self.kimi_files:
            path = self.root / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("placeholder\n", encoding="utf-8")
        pebble_dockerfile = self.root / "pebble4lunarwing/Dockerfile"
        pebble_dockerfile.parent.mkdir(parents=True, exist_ok=True)
        pebble_dockerfile.write_text("FROM scratch\n", encoding="utf-8")
        self.opencode_files = {}
        for worker, context in (("opencode", "opencode4lunarwing"), ("opencode2", "opencode2.4lunarwing")):
            directory = self.root / context
            (directory / "scripts").mkdir(parents=True)
            # Synthetic builder-executed patcher; the real lanes carry
            # check_models_dev_snapshot.py and prepare_reproducible_build.py.
            (directory / "scripts" / "builder_patcher.py").write_text("# fixture\n", encoding="utf-8")
            (directory / "Dockerfile").write_text(
                "FROM scratch AS builder\n"
                "COPY scripts/builder_patcher.py /build/patch.py\n"
                "FROM scratch AS runtime\n", encoding="utf-8",
            )
            self.opencode_files[worker] = [
                f"{context}/Dockerfile", f"{context}/scripts/builder_patcher.py",
            ]
        self.build_script = self.root / "build-worker-image.sh"
        self.write_build_script(kimi_files=self.kimi_files)

    def write_build_script(self, *, kimi_files, pebble_files=("pebble4lunarwing/Dockerfile",), opencode_files=None):
        kimi_list = "\n".join(kimi_files)
        pebble_list = "\n".join(pebble_files)
        opencode_blocks = ""
        for worker, paths in (self.opencode_files if opencode_files is None else opencode_files).items():
            entries = "\n".join(paths)
            opencode_blocks += f"    {worker})\n        input_files='{entries}'\n        ;;\n"
        self.build_script.write_text(
            "case \"$1\" in\n"
            "    pebble)\n"
            f"        input_files='{pebble_list}'\n"
            "        ;;\n"
            + opencode_blocks
            + "    kimi)\n"
            f"        input_files='{kimi_list}'\n"
            "        ;;\n"
            "esac\n",
            encoding="utf-8",
        )

    def errors(self):
        errors = []
        with mock.patch.multiple(
            config, WORKER_BUILD_SCRIPT=self.build_script, ROOT=self.root
        ):
            config.validate_worker_input_manifest(errors)
        return errors

    def test_complete_manifest_passes(self):
        self.assertEqual(self.errors(), [])

    def test_missing_listed_file_is_caught(self):
        (self.root / "pebble4lunarwing/Dockerfile").unlink()
        self.assertTrue(
            any("pebble" in error and "does not exist" in error for error in self.errors())
        )

    def test_unsafe_input_path_is_caught(self):
        self.write_build_script(kimi_files=self.kimi_files, pebble_files=("../outside",))
        self.assertTrue(
            any("pebble" in error and "safe relative" in error for error in self.errors())
        )

    def test_lane_without_input_files_is_caught(self):
        self.build_script.write_text(
            "case \"$1\" in\n"
            "    pebble)\n"
            "        source_ref=abc\n"
            "        ;;\n"
            "esac\n",
            encoding="utf-8",
        )
        self.assertTrue(
            any("pebble" in error and "input_files" in error for error in self.errors())
        )

    def test_kimi_core_input_omission_is_caught(self):
        reduced = [f for f in self.kimi_files if not f.endswith("entrypoint.sh")]
        self.write_build_script(kimi_files=reduced)
        self.assertTrue(
            any(
                "omits build-read input" in error and "entrypoint.sh" in error
                for error in self.errors()
            )
        )

    def test_kimi_runtime_input_omissions_are_caught(self):
        # IL-1: literal paths keep this independent of the core tuple used
        # by the fixture; dropping either required entry must fail this pin.
        for filename in ("health_server.py", "task_runner_bind.py", "agent_comm_protocol.json"):
            with self.subTest(filename=filename):
                relative = f"kimicode4lunarwing/{filename}"
                self.write_build_script(
                    kimi_files=[path for path in self.kimi_files if path != relative]
                )
                self.assertTrue(any(
                    "omits build-read input" in error and relative in error
                    for error in self.errors()
                ))

    def test_second_input_files_assignment_is_caught(self):
        # IL-3: the shell uses the last assignment, even though the parser
        # can still see the complete first list. Prefixes/+= count too.
        before, after = self.build_script.read_text(encoding="utf-8").rsplit(
            "        ;;", 1
        )
        for assignment in (
            "input_files=kimicode4lunarwing/Dockerfile",
            "input_files='kimicode4lunarwing/Dockerfile'",
            'input_files="kimicode4lunarwing/Dockerfile"',
            "export input_files=kimicode4lunarwing/Dockerfile",
            "declare -x input_files=kimicode4lunarwing/Dockerfile",
            "readonly input_files=kimicode4lunarwing/Dockerfile",
            "input_files+=x",
            "export input_files+=x",
        ):
            with self.subTest(assignment=assignment):
                self.build_script.write_text(
                    f"{before}        {assignment}\n        ;;{after}", encoding="utf-8"
                )
                self.assertTrue(any(
                    "kimi block" in error and "exactly once" in error
                    for error in self.errors()
                ))

    def test_input_files_assignment_outside_worker_blocks_is_caught(self):
        original = self.build_script.read_text(encoding="utf-8")
        assignment = "input_files=kimicode4lunarwing/Dockerfile\n"
        for text in (assignment + original, original + assignment):
            with self.subTest(text=text):
                self.build_script.write_text(text, encoding="utf-8")
                self.assertTrue(any("exactly once" in error for error in self.errors()))

    def test_assignment_counts_cannot_balance_across_workers(self):
        # A global count alone would miss a duplicate in kimi balanced by a
        # missing declaration in pebble. Check each block independently.
        text = self.build_script.read_text(encoding="utf-8").replace(
            "        input_files='pebble4lunarwing/Dockerfile'\n", ""
        ).replace(
            "    kimi)\n", "    kimi)\n        input_files=kimicode4lunarwing/Dockerfile\n"
        )
        self.build_script.write_text(text, encoding="utf-8")
        errors = self.errors()
        for worker in ("pebble", "kimi"):
            with self.subTest(worker=worker):
                self.assertTrue(any(
                    f"{worker} block" in error and "exactly once" in error for error in errors
                ))

    def test_commented_input_files_assignments_are_ignored(self):
        text = self.build_script.read_text(encoding="utf-8").replace(
            "    kimi)\n",
            "    kimi)\n        # input_files=old\n        # export input_files+=old\n",
        )
        self.build_script.write_text(text, encoding="utf-8")
        self.assertEqual(self.errors(), [])

    def test_unlisted_kimi_bridge_source_is_caught(self):
        # A new scripts/*.ts appears on disk (the Dockerfile's COPY glob picks
        # it up) but never joins the manifest.
        new_source = self.root / "kimicode4lunarwing/scripts/new_bridge.ts"
        new_source.write_text("// placeholder\n", encoding="utf-8")
        self.assertTrue(any("new_bridge.ts" in error for error in self.errors()))

    def test_unlisted_npm_test_suite_is_caught(self):
        # An absent source evades the on-disk glob. Check the literal suite
        # names in npm test, including shell quoting and relative paths.
        lane_scripts = self.root / "kimicode4lunarwing/scripts/package.json"
        lane_scripts.parent.mkdir(parents=True, exist_ok=True)
        lane_scripts.write_text(
            json.dumps({"scripts": {"test": (
                'node --test --test-timeout=600000 "./named_suite_test.js" '
                "'./other_test.js' && echo unrelated_test.js"
            )}}),
            encoding="utf-8",
        )
        # other_test.ts is listed, so only the unlisted named suite errors.
        listed_other = self.root / "kimicode4lunarwing/scripts/other_test.ts"
        listed_other.parent.mkdir(parents=True, exist_ok=True)
        listed_other.write_text("// placeholder\n", encoding="utf-8")
        self.write_build_script(
            kimi_files=self.kimi_files + ["kimicode4lunarwing/scripts/other_test.ts"]
        )
        errors = self.errors()
        suite_errors = [error for error in errors if "in-build" in error]
        self.assertEqual(len(suite_errors), 1, errors)
        self.assertIn("scripts/named_suite_test.ts", suite_errors[0])

    def test_broken_lane_package_json_defers_to_npm_ci(self):
        lane_scripts = self.root / "kimicode4lunarwing/scripts/package.json"
        lane_scripts.parent.mkdir(parents=True, exist_ok=True)
        for data in ("{not json", "null", '{"scripts":null}', '{"scripts":{"test":null}}'):
            with self.subTest(data=data):
                lane_scripts.write_text(data, encoding="utf-8")
                errors = self.errors()
                self.assertFalse(any("in-build" in error for error in errors), errors)

    def test_missing_kimi_block_defers_to_the_version_check(self):
        self.build_script.write_text(
            "case \"$1\" in\n"
            "    pebble)\n"
            "        input_files='pebble4lunarwing/Dockerfile'\n"
            "        ;;\n"
            "esac\n",
            encoding="utf-8",
        )
        self.assertEqual(self.errors(), [])

    def test_real_manifest_matches_the_real_tree(self):
        # Binds the check to the checked-in build script and worker tree, so
        # a build-worker-image.sh edit without a manifest update fails here
        # (and in ci-config via main()).
        errors = []
        config.validate_worker_input_manifest(errors)
        self.assertEqual(errors, [])

    def test_opencode_builder_script_omissions_are_caught(self):
        for worker in self.opencode_files:
            with self.subTest(worker=worker):
                entries = copy.deepcopy(self.opencode_files)
                missing = entries[worker].pop()
                self.write_build_script(kimi_files=self.kimi_files, opencode_files=entries)
                self.assertTrue(any(
                    f"{worker} worker-inputs" in error and missing in error for error in self.errors()
                ))

    def test_new_literal_builder_script_requires_manifest_entry(self):
        for worker, paths in self.opencode_files.items():
            with self.subTest(worker=worker):
                context = pathlib.PurePosixPath(paths[0]).parent.as_posix()
                dockerfile = self.root / context / "Dockerfile"
                original = dockerfile.read_text(encoding="utf-8")
                dockerfile.write_text(original.replace(
                    "FROM scratch AS runtime", "COPY scripts/new_helper.py /build/new.py\nFROM scratch AS runtime",
                ), encoding="utf-8")
                (self.root / context / "scripts/new_helper.py").write_text("# fixture\n", encoding="utf-8")
                self.assertTrue(any("new_helper.py" in error for error in self.errors()))
                entries = copy.deepcopy(self.opencode_files)
                entries[worker].append(f"{context}/scripts/new_helper.py")
                self.write_build_script(kimi_files=self.kimi_files, opencode_files=entries)
                self.assertEqual(self.errors(), [])
                dockerfile.write_text(original, encoding="utf-8")
                self.write_build_script(kimi_files=self.kimi_files)

    def write_pebble_dockerfile(self, *instructions):
        (self.root / "pebble4lunarwing/Dockerfile").write_text(
            "FROM scratch AS builder\n"
            + "\n".join(instructions)
            + "\nFROM scratch AS runtime\n",
            encoding="utf-8",
        )

    def test_pebble_runtime_copy_omission_is_caught(self):
        # WI#806: entrypoint-split.sh is COPY'd in the runtime stage and was
        # absent from the manifest, which the builder-only OpenCode check
        # could not see.
        (self.root / "pebble4lunarwing/entrypoint-split.sh").write_text("#!/bin/sh\n", encoding="utf-8")
        self.write_pebble_dockerfile(
            "COPY pebble4lunarwing/entrypoint-split.sh /usr/local/bin/entrypoint-split.sh"
        )
        self.assertTrue(any(
            "pebble" in error and "entrypoint-split.sh" in error for error in self.errors()
        ))
        self.write_build_script(
            kimi_files=self.kimi_files,
            pebble_files=("pebble4lunarwing/Dockerfile", "pebble4lunarwing/entrypoint-split.sh"),
        )
        self.assertEqual(self.errors(), [])

    def test_pebble_directory_copy_requires_every_file_beneath_it(self):
        # The bridge tree arrives as one `COPY .../src ./bridge/src`; a new
        # module must join the hand-maintained list, which is how
        # src/task_runner.rs went unhashed.
        (self.root / "pebble4lunarwing/src").mkdir(parents=True)
        for name in ("bridge.rs", "task_runner.rs"):
            (self.root / "pebble4lunarwing/src" / name).write_text("// fixture\n", encoding="utf-8")
        self.write_pebble_dockerfile("COPY pebble4lunarwing/src ./bridge/src")
        self.assertTrue(any(
            "pebble" in error and "src/task_runner.rs" in error for error in self.errors()
        ))
        self.write_build_script(
            kimi_files=self.kimi_files,
            pebble_files=(
                "pebble4lunarwing/Dockerfile",
                "pebble4lunarwing/src/bridge.rs",
                "pebble4lunarwing/src/task_runner.rs",
            ),
        )
        self.assertEqual(self.errors(), [])

    def test_pebble_cross_stage_copy_is_not_a_checkout_input(self):
        self.write_pebble_dockerfile(
            "COPY --from=builder /build/bridge/target/release/pebble4lunarwing /usr/local/bin/pebble"
        )
        self.assertEqual(self.errors(), [])

    def test_pebble_malformed_copy_fails_closed(self):
        self.write_pebble_dockerfile('COPY ["pebble4lunarwing/entrypoint.sh"')
        self.assertTrue(any("cannot inspect Dockerfile COPY inputs" in error for error in self.errors()))

    def test_pebble_copy_source_outside_context_is_ignored(self):
        (self.root / "elsewhere.sh").write_text("#!/bin/sh\n", encoding="utf-8")
        self.write_pebble_dockerfile("COPY elsewhere.sh /usr/local/bin/elsewhere.sh")
        self.assertEqual(self.errors(), [])

    def test_builder_copy_shell_json_options_and_continuations(self):
        for instruction in (
            "COPY scripts/helper.py /build/helper.py",
            "COPY --chown=0:0 ./scripts/helper.py /build/helper.py",
            'copy ["scripts/helper.py", "/build/helper.py"]',
            'COPY --chmod=0444 ["scripts/helper.py", "/build/helper.py"]',
            "COPY scripts/helper.py \\\n    scripts/second.py /build/",
        ):
            with self.subTest(instruction=instruction):
                text = f"FROM scratch AS builder\n{instruction}\nFROM scratch AS runtime\n"
                expected = {"scripts/helper.py"}
                if "second.py" in instruction:
                    expected.add("scripts/second.py")
                self.assertEqual(config.opencode_builder_script_inputs(text), expected)

    def test_builder_copy_skips_cross_stage_runtime_and_directory_sources(self):
        self.assertEqual(config.opencode_builder_script_inputs(
            "FROM scratch AS builder\n"
            "COPY --from=tools scripts/not-local.py /build/\n"
            "COPY scripts/ /build/scripts/\n"
            "COPY scripts/*.ts /build/scripts/\n"
            "FROM scratch AS runtime\n"
            "COPY scripts/not-a-builder-input.py /app/\n"
        ), set())

    def test_malformed_builder_copy_fails_closed(self):
        path = self.root / "opencode4lunarwing/Dockerfile"
        path.write_text('FROM scratch AS builder\nCOPY ["scripts/unclosed.py"\n', encoding="utf-8")
        self.assertTrue(any("cannot inspect builder COPY" in error for error in self.errors()))

    def test_real_builder_patch_manifest_omissions_are_caught(self):
        original = config.WORKER_BUILD_SCRIPT.read_text(encoding="utf-8")
        # WI#531 retired the photon-node fixer from both lanes, so the live
        # fixture is each lane's remaining builder-executed patch script: a
        # literal builder COPY input that must keep its provenance hash.
        for worker, missing in (
            ("opencode", "opencode4lunarwing/scripts/check_models_dev_snapshot.py"),
            ("opencode2", "opencode2.4lunarwing/scripts/prepare_reproducible_build.py"),
        ):
            with self.subTest(worker=worker):
                # A manifest entry is either followed by another entry or ends
                # the single-quoted list, where the next byte is the quote.
                for terminator in ("\n", "'"):
                    if missing + terminator in original:
                        break
                else:
                    self.fail(f"{missing} is not a manifest entry")
                self.build_script.write_text(original.replace(missing + terminator, terminator), encoding="utf-8")
                errors = []
                with mock.patch.object(config, "WORKER_BUILD_SCRIPT", self.build_script):
                    config.validate_worker_input_manifest(errors)
                self.assertTrue(any(
                    "omits builder COPY input" in error and missing in error for error in errors
                ))


class OpenCodeContextCopyManifestTests(unittest.TestCase):
    """WI#1167: the OpenCode lanes build from their own directory, so their
    Dockerfile COPY sources are context-relative and the repository-prefixed
    #806 reader sees none of them. Every local file a lane copies in any
    stage — runtime launchers, directory trees and the build-executed suites —
    must appear in that lane's worker-inputs manifest."""

    LANES = (("opencode", "opencode4lunarwing"), ("opencode2", "opencode2.4lunarwing"))

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.entries = {}
        for worker, context in self.LANES:
            directory = self.root / context
            (directory / "scripts" / "nested").mkdir(parents=True)
            (directory / "config").mkdir()
            for relative in (
                "entrypoint.sh",
                "entrypoint-split.sh",
                "NOTES.md",
                "scripts/bridge.ts",
                "scripts/bridge_test.ts",
                "scripts/nested/plugin.ts",
                "config/settings.json",
            ):
                (directory / relative).write_text("# fixture\n", encoding="utf-8")
            (directory / "Dockerfile").write_text(
                "FROM scratch AS builder\n"
                "COPY scripts/ /build/scripts/\n"
                "COPY --from=builder /out/bin/opencode /usr/local/bin/opencode\n"
                "FROM scratch AS runtime\n"
                "COPY entrypoint.sh entrypoint-split.sh ./\n"
                "COPY scripts/ ./scripts/\n"
                "COPY config/ ./config/\n",
                encoding="utf-8",
            )
            self.entries[worker] = [f"{context}/{path}" for path in (
                "Dockerfile", "entrypoint.sh", "entrypoint-split.sh", "scripts/bridge.ts",
                "scripts/bridge_test.ts", "scripts/nested/plugin.ts", "config/settings.json",
            )]

    def write_build_script(self, manifests):
        blocks = "".join(
            f"    {worker})\n        input_files='{chr(10).join(paths)}'\n        ;;\n"
            for worker, paths in manifests.items()
        )
        (self.root / "build-worker-image.sh").write_text(
            f"case \"$1\" in\n{blocks}esac\n", encoding="utf-8"
        )

    def errors(self):
        self.write_build_script(self.entries)
        errors = []
        with mock.patch.multiple(
            config, WORKER_BUILD_SCRIPT=self.root / "build-worker-image.sh", ROOT=self.root
        ):
            config.validate_worker_input_manifest(errors)
        return errors

    def test_complete_manifest_passes(self):
        self.assertEqual(self.errors(), [])

    def test_runtime_launcher_omission_is_caught(self):
        for worker, context in self.LANES:
            with self.subTest(worker=worker):
                self.entries[worker] = [
                    path for path in self.entries[worker]
                    if path != f"{context}/entrypoint-split.sh"
                ]
                self.assertTrue(any(
                    f"{worker} worker-inputs" in error and "entrypoint-split.sh" in error
                    for error in self.errors()
                ))
                self.entries[worker].append(f"{context}/entrypoint-split.sh")

    def test_nested_file_beneath_a_copied_directory_is_caught(self):
        for worker, context in self.LANES:
            with self.subTest(worker=worker):
                self.entries[worker] = [
                    path for path in self.entries[worker]
                    if path != f"{context}/scripts/nested/plugin.ts"
                ]
                self.assertTrue(any("scripts/nested/plugin.ts" in error for error in self.errors()))
                self.entries[worker].append(f"{context}/scripts/nested/plugin.ts")

    def test_new_test_under_a_copied_directory_requires_a_manifest_entry(self):
        for worker, context in self.LANES:
            with self.subTest(worker=worker):
                added = self.root / context / "scripts" / "new_suite_test.ts"
                added.write_text("// fixture\n", encoding="utf-8")
                self.assertTrue(any("new_suite_test.ts" in error for error in self.errors()))
                self.entries[worker].append(f"{context}/scripts/new_suite_test.ts")
                self.assertEqual(self.errors(), [])

    def test_cross_stage_and_build_output_sources_are_not_inputs(self):
        for worker, context in self.LANES:
            with self.subTest(worker=worker):
                dockerfile = self.root / context / "Dockerfile"
                original = dockerfile.read_text(encoding="utf-8")
                dockerfile.write_text(
                    original
                    + "COPY --from=builder /build/out/app /usr/local/bin/app\n"
                    + 'COPY --from=builder ["/out/[^Z]*.md", "/app/docs/"]\n'
                    + "COPY scripts/*.ts /build/scripts/\n",
                    encoding="utf-8",
                )
                (self.root / context / "target" / "release").mkdir(parents=True)
                (self.root / context / "target" / "release" / "app").write_text("x", encoding="utf-8")
                self.assertEqual(self.errors(), [])
                dockerfile.write_text(original, encoding="utf-8")

    def test_empty_copy_stage_is_not_a_cross_stage_exemption(self):
        for worker, context in self.LANES:
            dockerfile = self.root / context / "Dockerfile"
            original = dockerfile.read_text(encoding="utf-8")
            for options, expected in (
                ("--from= ", "empty COPY --from"),
                ('--from="" ', "empty COPY --from"),
                ("--from='' ", "empty COPY --from"),
                ("--chmod=0444  --from=\t", "empty COPY --from"),
                ('--from=" " ', "unsupported COPY --from"),
                ("--chmod=0444  --from=builder\t", None),
            ):
                with self.subTest(worker=worker, options=options):
                    dockerfile.write_text(
                        original + f"COPY {options}NOTES.md /app/\n",
                        encoding="utf-8",
                    )
                    errors = self.errors()
                    if expected is None:
                        self.assertEqual(errors, [])
                    else:
                        prefix = f"{worker} cannot inspect Dockerfile COPY inputs: {expected}"
                        self.assertTrue(any(error.startswith(prefix) for error in errors), errors)
            dockerfile.write_text(original, encoding="utf-8")

    def test_copy_arguments_retain_filename_whitespace_and_continuations(self):
        for worker, context in self.LANES:
            dockerfile = self.root / context / "Dockerfile"
            original = dockerfile.read_text(encoding="utf-8")
            (dockerfile.parent / "Guide  v1.md").write_text("fixture", encoding="utf-8")
            for instruction, name in (
                ('COPY --chmod=0444  ["Guide  v1.md", "/app/"]', "Guide  v1.md"),
                ("COPY NOT\\\nES.md /app/", "NOTES.md"),
                ("COPY entrypoint.sh\\\n  NOT\\\nES.md /app/", "NOTES.md"),
            ):
                with self.subTest(worker=worker, instruction=instruction):
                    dockerfile.write_text(original + instruction + "\n", encoding="utf-8")
                    path = f"{context}/{name}"
                    self.assertIn(
                        f"{worker} worker-inputs manifest omits Dockerfile COPY input {path!r}",
                        self.errors(),
                    )
                    self.entries[worker].append(path)
                    self.assertEqual(self.errors(), [])
                    self.entries[worker].remove(path)
            dockerfile.write_text(original, encoding="utf-8")

    def test_dropping_the_dockerfile_row_is_caught(self):
        # AZV-1: the Dockerfile is a build input of its own, not a copy of
        # itself, so no COPY-derived row can stand in for it.
        for worker, context in self.LANES:
            with self.subTest(worker=worker):
                self.entries[worker] = [
                    path for path in self.entries[worker] if path != f"{context}/Dockerfile"
                ]
                self.assertTrue(any(
                    f"{worker} worker-inputs" in error and f"{context}/Dockerfile" in error
                    for error in self.errors()
                ))
                self.entries[worker].append(f"{context}/Dockerfile")

    def test_leading_slash_source_requires_a_manifest_entry(self):
        # AZV-2: BuildKit resolves `/NOTES.md` against the build context root,
        # so it is a local input even though it looks filesystem-absolute.
        for worker, context in self.LANES:
            with self.subTest(worker=worker):
                dockerfile = self.root / context / "Dockerfile"
                original = dockerfile.read_text(encoding="utf-8")
                dockerfile.write_text(
                    original + "COPY /NOTES.md /app/docs/NOTES.md\n", encoding="utf-8"
                )
                self.assertTrue(any(f"{context}/NOTES.md" in error for error in self.errors()))
                dockerfile.write_text(
                    original + 'COPY ["/NOTES.md", "/app/docs/NOTES.md"]\n', encoding="utf-8"
                )
                self.assertTrue(any(f"{context}/NOTES.md" in error for error in self.errors()))
                self.entries[worker].append(f"{context}/NOTES.md")
                self.assertEqual(self.errors(), [])
                self.entries[worker].remove(f"{context}/NOTES.md")
                dockerfile.write_text(original, encoding="utf-8")

    def test_glob_source_outside_the_copied_tree_requires_a_manifest_entry(self):
        # AZV-2: a pattern outside scripts/ must be expanded, not dropped —
        # `*.md` here matches NOTES.md, which no directory COPY already covers.
        for worker, context in self.LANES:
            with self.subTest(worker=worker):
                dockerfile = self.root / context / "Dockerfile"
                original = dockerfile.read_text(encoding="utf-8")
                for source in ("*.md", "//NOT?S.md"):
                    dockerfile.write_text(original + f"COPY {source} /app/docs/\n", encoding="utf-8")
                    self.assertTrue(any(f"{context}/NOTES.md" in error for error in self.errors()))
                    self.entries[worker].append(f"{context}/NOTES.md")
                    self.assertEqual(self.errors(), [])
                    self.entries[worker].remove(f"{context}/NOTES.md")
                dockerfile.write_text(original, encoding="utf-8")

    def test_unsupported_local_copy_sources_fail_closed(self):
        # BAM-1: these sources must not disappear as if they were --from= copies.
        for worker, context in self.LANES:
            dockerfile = self.root / context / "Dockerfile"
            original = dockerfile.read_text(encoding="utf-8")
            for instruction in (
                "COPY ../NOTES.md /app/docs/",
                "COPY config/../NOTES.md /app/docs/",
                'COPY ["[^Z]*.md", "/app/docs/"]',
                "COPY --chmod=0444 entrypoint.sh **/*.md /app/docs/",
                "ARG MANUAL=NOTES.md\nCOPY ${MANUAL} /app/docs/",
                'ARG MANUAL=NOTES.md\nCOPY ["$MANUAL", "/app/docs/"]',
                r'COPY ["NOT\\ES.md", "/app/docs/"]',
                r"COPY -- NOT\ES.md /app/docs/",
            ):
                with self.subTest(worker=worker, instruction=instruction):
                    dockerfile.write_text(original + instruction + "\n", encoding="utf-8")
                    errors = self.errors()
                    self.assertTrue(any(
                        f"{worker} cannot inspect Dockerfile COPY inputs" in error
                        and "unsupported local COPY source" in error for error in errors
                    ), errors)
            dockerfile.write_text(original, encoding="utf-8")

    def test_real_manifest_matches_the_real_tree(self):
        # Binds the check to the checked-in build script and both lanes, so a
        # Dockerfile or manifest edit that drops a copied file fails here and
        # in ci-config via main().
        errors = []
        config.validate_worker_input_manifest(errors)
        self.assertEqual(errors, [])

    def test_real_lanes_cover_every_build_executed_suite(self):
        # The 12 suites the old manifests omitted; a manifest edit that drops
        # any of them must fail ci-config.
        build_script = config.WORKER_BUILD_SCRIPT.read_text(encoding="utf-8")
        blocks = config.worker_case_blocks(build_script)
        for worker, suites in (
            ("opencode", (
                "scripts/path_expand_test.ts", "scripts/task_identity_test.ts",
                "scripts/opencode_result_test.ts", "scripts/opencode_task_executor_test.ts",
                "scripts/lunarwing_bridge_test.ts", "scripts/lunarwing_tool_proxy_test.ts",
                "scripts/lunarwing_tool_plugin_test.ts", "scripts/task_runner_test.ts",
                "scripts/study_notes_config_test.py",
            )),
            ("opencode2", (
                "scripts/prepare_reproducible_build_test.py",
                "scripts/study_notes_config_test.py",
                "scripts/task_runner_test.ts",
            )),
        ):
            context = config.OPENCODE_CONTEXT_COPY_LANES[worker]
            entries = {entry for entry in config.worker_input_files(blocks[worker]) if entry}
            for suite in suites:
                with self.subTest(worker=worker, suite=suite):
                    self.assertIn(f"{context}/{suite}", entries)


class BunImageTieTests(unittest.TestCase):
    """MR !1552 ER-5 ties CI_BUN_IMAGE to the worker Dockerfile's oven/bun
    FROM digest(s); MR !1566 EZ-3 makes that cross-check fail closed."""

    BUN_DIGEST = "9114c058aeae42162ee16dd5084b95fe9473970bb6bcb5b232ab1630f0546895"
    OTHER_DIGEST = "0" * 64

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.dockerfile = self.root / "Dockerfile"
        # Sibling fixture: the CI_NODE_IMAGE and CI_DEBIAN_SNAPSHOT ties also
        # run here, so pin a matching kimi Dockerfile to keep the bun cases
        # hermetic.
        self.kimi_dockerfile = self.root / "Dockerfile.kimi"
        self.kimi_dockerfile.write_text(
            "ARG DEBIAN_SNAPSHOT=20260906T000000Z\n"
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.OTHER_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        # Sibling fixture: the opencode2 bun tie (MR !1669 review IK-2) also
        # runs here; patch it too so the tests never read the real file
        # (whose digest happens to equal BUN_DIGEST and would pass silently).
        self.opencode2_dockerfile = self.root / "Dockerfile.opencode2"
        self.opencode2_dockerfile.write_text(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        self.lunardepth_dockerfile = self.root / "Dockerfile.lunardepth"
        self.lunardepth_dockerfile.write_text(
            "ARG DEBIAN_SNAPSHOT=20260906T000000Z\n"
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.OTHER_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        pin = f"docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST}"
        self.variables = {
            "CI_LINT_IMAGE": f"docker.io/library/python:3.12@sha256:{self.OTHER_DIGEST}",
            "CI_RUST_IMAGE": f"docker.io/library/rust:1.96.1@sha256:{self.OTHER_DIGEST}",
            # WI#1083: validate_ci_tool_image_pins now requires this pin too.
            "CI_PG_TLS_KEX_IMAGE": f"docker.io/library/rust:1.96.1-trixie@sha256:{self.OTHER_DIGEST}",
            "CI_GITLEAKS_IMAGE": f"docker.io/zricethezav/gitleaks:v8.30.1@sha256:{self.OTHER_DIGEST}",
            "CI_BUN_IMAGE": pin,
            "CI_NODE_IMAGE": f"docker.io/library/node:22-bookworm-slim@sha256:{self.OTHER_DIGEST}",
            "CI_DEBIAN_SNAPSHOT": "20260906T000000Z",
        }
        self.merged = {
            ".worker-candidate": {"image": "docker.io/moby/buildkit:v0.34.1-rootless@sha256:f68752a5a94acfcdad2d07867b7075601a421638e17fc5f28efc1c814d0c4f89"},
            ".worker-scan": {"image": "docker.io/aquasec/trivy:0.76.1@sha256:790fd66d1697395d8693d1acaa1ea702406a20f109b6fc7bac8db623eca6c06c"},
            ".worker-promotion": {"image": "docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b"},
            "rust-test-postgres-integration": {
                "services": [{"name": config.REVIEWED_PG_IMAGE}],
            },
        }

    def write_dockerfile(self, text: str) -> None:
        self.dockerfile.write_text(text, encoding="utf-8")

    def errors(self):
        errors = []
        with mock.patch.multiple(
            config,
            OPENCODE_DOCKERFILE=self.dockerfile,
            OPENCODE2_DOCKERFILE=self.opencode2_dockerfile,
            KIMI_DOCKERFILE=self.kimi_dockerfile,
            LUNARDEPTH_DOCKERFILE=self.lunardepth_dockerfile,
        ):
            config.validate_ci_tool_image_pins(self.merged, self.variables, errors)
        return errors

    def test_matching_digests_pass(self):
        self.write_dockerfile(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n"
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS runtime\n"
        )
        self.assertEqual(self.errors(), [])

    def test_buildkit_tag_and_digest_must_both_match_reviewed_pin(self):
        self.write_dockerfile(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n"
        )
        self.assertEqual(self.errors(), [])
        tag, digest = self.merged[".worker-candidate"]["image"].split("@")
        for image in (
            f"{tag}@sha256:{self.OTHER_DIGEST}",
            f"docker.io/moby/buildkit:v0.0.0-rootless@{digest}",
        ):
            with self.subTest(image=image):
                self.merged[".worker-candidate"]["image"] = image
                errors = self.errors()
                self.assertEqual(len(errors), 1, errors)
                self.assertIn(".worker-candidate image", errors[0])
                self.assertIn("differs from the reviewed pin", errors[0])

    def test_digest_mismatch_is_caught(self):
        self.write_dockerfile(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST[:-1]}0 AS builder\n"
        )
        self.assertTrue(any("CI_BUN_IMAGE digest must match" in error for error in self.errors()))

    def test_two_stage_drift_is_caught(self):
        # Builder matches the variable but the runtime stage drifts: only a
        # set-equality comparison catches this; an any-match check would not.
        self.write_dockerfile(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n"
            f"FROM docker.io/oven/bun:debian@sha256:{self.OTHER_DIGEST} AS runtime\n"
        )
        self.assertTrue(any("CI_BUN_IMAGE digest must match" in error for error in self.errors()))

    def test_opencode2_bun_drift_is_caught(self):
        # MR !1669 review IK-2: the worker-opencode2-ts lane runs on
        # CI_BUN_IMAGE, so the opencode2 Dockerfile's bun digest must be
        # cross-checked too.
        self.opencode2_dockerfile.write_text(
            f"FROM docker.io/oven/bun:debian@sha256:{self.OTHER_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        self.assertTrue(
            any(
                "CI_BUN_IMAGE digest must match" in error and "opencode2.4lunarwing" in error
                for error in self.errors()
            )
        )

    def test_missing_dockerfile_is_caught(self):
        self.assertTrue(any("Dockerfile missing" in error for error in self.errors()))

    def test_no_bun_from_is_caught(self):
        self.write_dockerfile(f"FROM docker.io/library/python:3.12@sha256:{self.OTHER_DIGEST}\n")
        self.assertTrue(any("no oven/bun FROM" in error for error in self.errors()))

    def test_tag_only_bun_from_is_caught(self):
        self.write_dockerfile("FROM docker.io/oven/bun:debian AS builder\n")
        self.assertTrue(any("not pinned" in error for error in self.errors()))

    def test_uppercase_digest_bun_from_is_caught(self):
        self.write_dockerfile(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST.upper()} AS builder\n"
        )
        self.assertTrue(any("not pinned" in error for error in self.errors()))

    def test_pgvector_service_requires_the_reviewed_tenant_image(self):
        self.write_dockerfile(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n"
        )
        for image in (
            "docker.io/pgvector/pgvector:pg16",
            f"docker.io/pgvector/pgvector:pg16@sha256:{self.OTHER_DIGEST}",
        ):
            with self.subTest(image=image):
                self.merged["rust-test-postgres-integration"]["services"] = [{"name": image}]
                errors = self.errors()
                self.assertEqual(len(errors), 1, errors)
                self.assertIn("reviewed tenant pgvector service", errors[0])

    def test_mt_admin_pg_image_must_match_ci(self):
        self.write_dockerfile(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n"
        )
        script = self.root / "lunarwing-mt-admin.sh"
        script.write_text(
            'PG_IMAGE="${LUNARWING_MT_PG_IMAGE:-docker.io/pgvector/pgvector:pg16@sha256:'
            + self.OTHER_DIGEST
            + '}"\n',
            encoding="utf-8",
        )
        with mock.patch.object(config, "MT_ADMIN_SCRIPT", script):
            errors = self.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("mt-admin PG_IMAGE", errors[0])
        self.assertIn("differs from the CI/reviewed pgvector image", errors[0])


class DevPgImagePinTests(unittest.TestCase):
    """WI#1122: the dev-only PostgreSQL surfaces must default to the reviewed pin.

    `ic/docker-compose.yml` and the XMPP test env used the floating
    `pgvector/pgvector:pg16` tag, which was repointed on 2026-12-08 to pgvector
    1.0.0 on Debian trixie while the tenant/CI digest stayed at 0.8.7 on
    bookworm. Nothing in-repo recorded the move, and nothing would have caught a
    reintroduction, so `validate_dev_pg_image_pins` now rejects any default that
    is not the reviewed digest — including a tag-only default, which is the
    drift that happened.
    """

    OTHER_DIGEST = "0" * 64
    HARNESS_PIN = 'PG_IMAGE="${LUNARWING_TEST_PG_IMAGE:-' + config.REVIEWED_PG_IMAGE + '}"\n'
    PINNED_COMPOSE_IMAGE = "    image: ${LUNARWING_DEV_PG_IMAGE:-" + config.REVIEWED_PG_IMAGE + "}"

    def compose_with(self, body: str) -> None:
        """WI#1126: a compose file whose service order and key set are explicit.

        The pre-WI#1126 fixture always emitted one service named `postgres`, so
        no test ever exercised the shapes that made the gate fail open.
        """
        self.compose.write_text("services:\n" + body, encoding="utf-8")

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.compose = self.root / "docker-compose.yml"
        self.harness = self.root / "lunarwing-xmpp-test-env.sh"

    def write_compose(self, image_line: str) -> None:
        self.compose.write_text(f"services:\n  postgres:\n{image_line}\n", encoding="utf-8")

    def write_harness(self, text: str) -> None:
        self.harness.write_text(text, encoding="utf-8")

    def errors(self):
        errors = []
        with mock.patch.multiple(
            config, DEV_COMPOSE=self.compose, XMPP_TEST_ENV=self.harness
        ):
            config.validate_dev_pg_image_pins(errors)
        return errors

    def test_checked_in_surfaces_are_pinned(self):
        # The real tree must satisfy the gate; a green suite on drifted files
        # would mean the validator is not reading them.
        errors = []
        config.validate_dev_pg_image_pins(errors)
        self.assertEqual(errors, [])

    def test_compose_pinned_default_passes(self):
        self.write_compose(f"    image: ${{LUNARWING_DEV_PG_IMAGE:-{config.REVIEWED_PG_IMAGE}}}")
        self.write_harness(self.HARNESS_PIN)
        self.assertEqual(self.errors(), [])

    def test_compose_floating_tag_is_rejected(self):
        self.write_compose("    image: pgvector/pgvector:pg16")
        self.write_harness(self.HARNESS_PIN)
        errors = self.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("ic/docker-compose.yml postgres image", errors[0])
        self.assertIn("does not default to the reviewed pgvector image", errors[0])

    def test_compose_other_digest_is_rejected(self):
        self.write_compose(
            "    image: ${LUNARWING_DEV_PG_IMAGE:-docker.io/pgvector/pgvector:pg16@sha256:"
            + self.OTHER_DIGEST
            + "}"
        )
        self.write_harness(self.HARNESS_PIN)
        errors = self.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("does not default to the reviewed pgvector image", errors[0])

    def test_compose_without_a_literal_image_line_is_rejected(self):
        self.write_compose("    ports: []")
        self.write_harness(self.HARNESS_PIN)
        errors = self.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("no literal postgres image: line", errors[0])

    def test_harness_floating_default_is_rejected(self):
        self.write_compose(f"    image: ${{LUNARWING_DEV_PG_IMAGE:-{config.REVIEWED_PG_IMAGE}}}")
        self.write_harness('PG_IMAGE="${LUNARWING_TEST_PG_IMAGE:-pgvector/pgvector:pg16}"\n')
        errors = self.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("XMPP test env PG_IMAGE", errors[0])
        self.assertIn("differs from the CI/reviewed pgvector image", errors[0])

    def test_harness_without_a_pg_image_default_is_rejected(self):
        self.write_compose(f"    image: ${{LUNARWING_DEV_PG_IMAGE:-{config.REVIEWED_PG_IMAGE}}}")
        self.write_harness("start_postgres() { docker run -d pgvector/pgvector:pg16; }\n")
        errors = self.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("no PG_IMAGE default", errors[0])

    def test_harness_bare_tag_on_docker_run_is_rejected(self):
        # A pinned PG_IMAGE default is not enough if docker run still names the
        # floating tag directly; that is the pre-WI#1122 shape.
        self.write_compose(f"    image: ${{LUNARWING_DEV_PG_IMAGE:-{config.REVIEWED_PG_IMAGE}}}")
        self.write_harness(
            self.HARNESS_PIN
            + "start_postgres() {\n"
            + "      docker run -d \\\n"
            + "        pgvector/pgvector:pg16 >/dev/null\n"
            + "}\n"
        )
        errors = self.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("passes a bare pgvector/pgvector:pg16 to docker run", errors[0])

    # --- WI#1126: the gate must read the effective configuration ------------

    def assert_rejected(self, fragment: str, **files) -> None:
        """Negative control: the pinned fixture passes, the crafted one does not."""
        self.write_compose(self.PINNED_COMPOSE_IMAGE)
        self.write_harness(self.HARNESS_PIN)
        self.assertEqual(self.errors(), [], "the pinned control must stay green")
        if "compose" in files:
            self.compose.write_text("services:\n" + files["compose"], encoding="utf-8")
        if "harness" in files:
            self.write_harness(files["harness"])
        errors = self.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn(fragment, errors[0])

    def test_compose_service_before_postgres_cannot_carry_the_pin(self):
        self.assert_rejected(
            "ic/docker-compose.yml postgres image",
            compose=(
                "  pgadmin:\n    image: ${LUNARWING_DEV_PG_IMAGE:-"
                + config.REVIEWED_PG_IMAGE
                + "}\n  postgres:\n    image: pgvector/pgvector:pg16\n"
            ),
        )

    def test_compose_second_pgvector_service_floating_is_rejected(self):
        self.assert_rejected(
            "service 'postgres-replica' image",
            compose=(
                "  postgres:\n"
                + self.PINNED_COMPOSE_IMAGE
                + "\n  postgres-replica:\n    image: pgvector/pgvector:pg16\n"
            ),
        )

    def test_compose_duplicate_postgres_key_floating_is_rejected(self):
        self.assert_rejected(
            "ic/docker-compose.yml postgres image",
            compose=(
                "  postgres:\n"
                + self.PINNED_COMPOSE_IMAGE
                + "\n  postgres:\n    image: pgvector/pgvector:pg16\n"
            ),
        )

    def test_compose_without_a_postgres_service_is_rejected(self):
        self.assert_rejected(
            "has no `postgres` service",
            compose="  pgadmin:\n    image: ${LUNARWING_DEV_PG_IMAGE:-"
            + config.REVIEWED_PG_IMAGE
            + "}\n",
        )

    def test_compose_non_pgvector_sibling_is_not_a_pgvector_gate(self):
        self.compose_with(
            "  postgres:\n"
            + self.PINNED_COMPOSE_IMAGE
            + "\n  redis:\n    image: docker.io/library/redis:7\n"
        )
        self.write_harness(self.HARNESS_PIN)
        self.assertEqual(self.errors(), [])

    def test_compose_sibling_pinned_by_digest_without_a_tag_passes(self):
        self.compose_with(
            "  postgres:\n"
            + self.PINNED_COMPOSE_IMAGE
            + "\n  pgmirror:\n    image: mirror.local/pgvector@sha256:"
            + config.REVIEWED_PG_DIGEST
            + "\n"
        )
        self.write_harness(self.HARNESS_PIN)
        self.assertEqual(self.errors(), [])

    def test_compose_sibling_pinned_by_tag_and_digest_passes(self):
        self.compose_with(
            "  postgres:\n"
            + self.PINNED_COMPOSE_IMAGE
            + "\n  pgmirror:\n    image: ghcr.io/pgvector/pgvector:pg16@sha256:"
            + config.REVIEWED_PG_DIGEST
            + "\n"
        )
        self.write_harness(self.HARNESS_PIN)
        self.assertEqual(self.errors(), [])

    def test_compose_sibling_mirror_floating_is_rejected(self):
        self.assert_rejected(
            "service 'pgmirror' image",
            compose=(
                "  postgres:\n"
                + self.PINNED_COMPOSE_IMAGE
                + "\n  pgmirror:\n    image: mirror.local/pgvector\n"
            ),
        )

    def test_compose_sibling_other_digest_is_rejected(self):
        self.assert_rejected(
            "service 'pgmirror' image",
            compose=(
                "  postgres:\n"
                + self.PINNED_COMPOSE_IMAGE
                + "\n  pgmirror:\n    image: mirror.local/pgvector@sha256:"
                + self.OTHER_DIGEST
                + "\n"
            ),
        )

    def test_compose_unparseable_yaml_fails_closed(self):
        self.write_compose(self.PINNED_COMPOSE_IMAGE)
        self.write_harness(self.HARNESS_PIN)
        self.assertEqual(self.errors(), [])
        self.compose.write_text("services: [unclosed\n", encoding="utf-8")
        errors = self.errors()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("cannot verify the dev PostgreSQL image", errors[0])

    def test_compose_postgres_without_the_override_is_rejected(self):
        self.assert_rejected(
            "must keep the LUNARWING_DEV_PG_IMAGE override",
            compose="  postgres:\n    image: " + config.REVIEWED_PG_IMAGE + "\n",
        )

    def test_compose_merge_key_resolves_to_the_pinned_image(self):
        self.compose_with(
            "  x-pg: &pg\n"
            + self.PINNED_COMPOSE_IMAGE
            + "\n  postgres:\n    <<: *pg\n"
        )
        self.write_harness(self.HARNESS_PIN)
        self.assertEqual(self.errors(), [])

    def test_harness_bare_tag_at_column_zero_is_rejected(self):
        self.assert_rejected(
            "passes a bare pgvector/pgvector:pg16 to docker run",
            harness=self.HARNESS_PIN + "pgvector/pgvector:pg16\n",
        )

    def test_harness_bare_tag_after_a_word_is_rejected(self):
        self.assert_rejected(
            "passes a bare pgvector/pgvector:pg16 to docker run",
            harness=self.HARNESS_PIN + "echo pgvector/pgvector:pg16\n",
        )

    def test_harness_bare_tag_with_a_registry_prefix_is_rejected(self):
        self.assert_rejected(
            "passes a bare docker.io/pgvector/pgvector:pg16 to docker run",
            harness=self.HARNESS_PIN + "docker run -d docker.io/pgvector/pgvector:pg16\n",
        )

    def test_harness_default_expansion_of_the_tag_is_rejected(self):
        # `${X:-pgvector/pgvector:pg16}` is a floating tag by another name: it
        # is not a PG_IMAGE assignment, so only the token scan can see it.
        self.assert_rejected(
            "passes a bare pgvector/pgvector:pg16 to docker run",
            harness=self.HARNESS_PIN + 'docker run -d "${X:-pgvector/pgvector:pg16}"\n',
        )

    def test_harness_pinned_tag_and_digest_on_docker_run_passes(self):
        self.write_compose(self.PINNED_COMPOSE_IMAGE)
        self.write_harness(
            self.HARNESS_PIN
            + "docker run -d pgvector/pgvector:pg16@sha256:"
            + config.REVIEWED_PG_DIGEST
            + "\n"
        )
        self.assertEqual(self.errors(), [])

    def test_harness_comment_naming_the_tag_passes(self):
        self.write_compose(self.PINNED_COMPOSE_IMAGE)
        self.write_harness(
            self.HARNESS_PIN
            + "# WI#1122: the floating pgvector/pgvector:pg16 tag was repointed\n"
            + "start_postgres() { docker run -d \"$PG_IMAGE\" >/dev/null; }\n"
        )
        self.assertEqual(self.errors(), [])

    def test_harness_second_assignment_floating_is_rejected(self):
        self.assert_rejected(
            "XMPP test env PG_IMAGE",
            harness=(
                self.HARNESS_PIN
                + "start_postgres() {\n"
                + '  PG_IMAGE="pgvector/pgvector:pg16"\n'
                + '  docker run -d "$PG_IMAGE" >/dev/null\n'
                + "}\n"
            ),
        )

    def test_harness_second_assignment_pinned_passes(self):
        self.write_compose(self.PINNED_COMPOSE_IMAGE)
        self.write_harness(
            self.HARNESS_PIN
            + "start_postgres() {\n"
            + '  PG_IMAGE="docker.io/pgvector/pgvector:pg16@sha256:'
            + config.REVIEWED_PG_DIGEST
            + '"\n'
            + '  docker run -d "$PG_IMAGE" >/dev/null\n'
            + "}\n"
        )
        self.assertEqual(self.errors(), [])

    def test_harness_uppercase_sha_pin_passes(self):
        # A digest is a content address: no spelling of it resolves to a
        # floating tag, so the comparison must not be case-sensitive.
        self.write_compose(self.PINNED_COMPOSE_IMAGE)
        self.write_harness(
            'PG_IMAGE="${LUNARWING_TEST_PG_IMAGE:-docker.io/pgvector/pgvector:pg16@SHA256:'
            + config.REVIEWED_PG_DIGEST.upper()
            + '}"\n'
        )
        self.assertEqual(self.errors(), [])

    def test_harness_indented_bare_tag_still_rejected(self):
        self.assert_rejected(
            "passes a bare pgvector/pgvector:pg16 to docker run",
            harness=self.HARNESS_PIN + "      pgvector/pgvector:pg16 >/dev/null\n",
        )


class TrustSensitiveImagePinTests(unittest.TestCase):
    """WI#1083: every trust-sensitive image pin must stay a pin.

    `validate_ci_tool_image_pins` is the only thing that rejects a missing or
    tag-only image pin, and no cross-check covers most of them: dropping
    CI_LINT_IMAGE, CI_RUST_IMAGE, CI_GITLEAKS_IMAGE, CI_BUN_IMAGE or
    CI_PG_TLS_KEX_IMAGE from `trust_sensitive` left this module fully green.
    These tests walk the whole set, so no entry can be dropped without
    failing the suite — the "gate that silently does not run" failure #1083
    exists to close, one layer up.

    The validator is called directly with an empty `merged`, so the assertions
    do not depend on any class's Dockerfile fixture; the unrelated errors that
    empty config produces can only add noise, never satisfy an assertion,
    because the trust-sensitive loop runs before every cross-check.
    """

    TRUST_SENSITIVE = (
        "CI_LINT_IMAGE",
        "CI_RUST_IMAGE",
        "CI_GITLEAKS_IMAGE",
        "CI_BUN_IMAGE",
        "CI_NODE_IMAGE",
        "CI_PG_TLS_KEX_IMAGE",
    )

    BASE = {
        "CI_LINT_IMAGE": "docker.io/library/python:3.12@sha256:" + "0" * 64,
        "CI_RUST_IMAGE": "docker.io/library/rust:1.96.1@sha256:" + "0" * 64,
        "CI_GITLEAKS_IMAGE": "docker.io/zricethezav/gitleaks:v8.30.1@sha256:" + "0" * 64,
        "CI_BUN_IMAGE": "docker.io/oven/bun:debian@sha256:" + "0" * 64,
        "CI_NODE_IMAGE": "docker.io/library/node:22-bookworm-slim@sha256:" + "0" * 64,
        "CI_PG_TLS_KEX_IMAGE": "docker.io/library/rust:1.96.1-trixie@sha256:" + "0" * 64,
    }

    def errors(self, variables):
        errors = []
        config.validate_ci_tool_image_pins({}, variables, errors)
        return errors

    def test_base_pins_produce_no_pin_errors(self):
        # Guards the fixture: a typo in BASE would make the subTests below
        # pass for the wrong reason. Only the trust-sensitive loop's own
        # errors count — the empty merged config also produces cross-check
        # errors that merely name CI_BUN_IMAGE / CI_NODE_IMAGE.
        errors = self.errors(dict(self.BASE))
        pin_errors = [
            error
            for error in errors
            if "must declare" in error or "is not digest-pinned" in error
        ]
        self.assertEqual(pin_errors, [], errors)

    def test_each_trust_sensitive_pin_must_be_declared(self):
        for name in self.TRUST_SENSITIVE:
            with self.subTest(name=name):
                variables = {k: v for k, v in self.BASE.items() if k != name}
                errors = self.errors(variables)
                self.assertTrue(
                    any(name in error and "must declare" in error for error in errors),
                    errors,
                )

    def test_each_trust_sensitive_pin_must_be_digest_pinned(self):
        for name in self.TRUST_SENSITIVE:
            with self.subTest(name=name):
                variables = dict(self.BASE)
                variables[name] = self.BASE[name].split("@sha256:")[0]
                errors = self.errors(variables)
                self.assertTrue(
                    any(name in error and "digest-pinned" in error for error in errors),
                    errors,
                )

    def test_pg_tls_kex_image_cannot_use_an_unsupported_toolchain(self):
        for tag in (
            f"{config.EXPECTED_RUST_VERSION}-bookworm",
            "1.70.0-trixie",
        ):
            with self.subTest(tag=tag):
                variables = dict(self.BASE)
                variables["CI_PG_TLS_KEX_IMAGE"] = (
                    f"docker.io/library/rust:{tag}@sha256:" + "0" * 64
                )
                errors = self.errors(variables)
                self.assertTrue(
                    any("CI_PG_TLS_KEX_IMAGE" in error and "trixie" in error for error in errors),
                    errors,
                )

    def test_postgres_lane_cannot_detach_from_the_pg_tls_kex_image(self):
        merged = {
            "rust-test-postgres-integration": {
                "image": {"name": "$CI_RUST_IMAGE"},
                "script": ["bash .gitlab/scripts/install-pg-tls-kex-test-server.sh"],
                "services": [{"name": config.REVIEWED_PG_IMAGE}],
            },
        }
        errors = []
        config.validate_ci_tool_image_pins(merged, dict(self.BASE), errors)
        self.assertTrue(
            any("must use CI_PG_TLS_KEX_IMAGE" in error for error in errors),
            errors,
        )

    def test_postgres_lane_image_reference_is_accepted(self):
        merged = {
            "rust-test-postgres-integration": {
                "image": {"name": "$CI_PG_TLS_KEX_IMAGE"},
                "script": ["bash .gitlab/scripts/install-pg-tls-kex-test-server.sh"],
                "services": [{"name": config.REVIEWED_PG_IMAGE}],
            },
        }
        errors = []
        config.validate_ci_tool_image_pins(merged, dict(self.BASE), errors)
        self.assertFalse(any("must use CI_PG_TLS_KEX_IMAGE" in error for error in errors))

    def test_main_runs_the_image_pin_validator(self):
        # Same class as the GV-2 pin for the TS lanes: deleting the main()
        # call must not pass the suite.
        with mock.patch.object(config, "validate_ci_tool_image_pins") as pin_check:
            self.assertEqual(config.main(), 0)
        pin_check.assert_called_once()


class NodeImageTieTests(unittest.TestCase):
    """WI#324 (MR !1590 review GB-2) ties CI_NODE_IMAGE to the kimi worker
    Dockerfile's node FROM digest(s), failing closed like the bun tie."""

    NODE_DIGEST = "83f487e0a63425e5b4d146fb5e5be574bcbe1b7b843d3ebafdd95eaf7767a7e5"
    BUN_DIGEST = "9114c058aeae42162ee16dd5084b95fe9473970bb6bcb5b232ab1630f0546895"
    OTHER_DIGEST = "0" * 64
    SNAPSHOT = "20260906T000000Z"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.dockerfile = self.root / "Dockerfile"
        # Sibling fixture: the CI_BUN_IMAGE tie also runs here, so pin a
        # matching opencode Dockerfile to keep the node cases hermetic.
        self.opencode_dockerfile = self.root / "Dockerfile.opencode"
        self.opencode_dockerfile.write_text(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        # Sibling fixture: the opencode2 bun tie (MR !1669 review IK-2) also
        # runs here; patch it too so the tests never read the real file.
        self.opencode2_dockerfile = self.root / "Dockerfile.opencode2"
        self.opencode2_dockerfile.write_text(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        self.lunardepth_dockerfile = self.root / "Dockerfile.lunardepth"
        self.lunardepth_dockerfile.write_text(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        self.variables = {
            "CI_LINT_IMAGE": f"docker.io/library/python:3.12@sha256:{self.OTHER_DIGEST}",
            "CI_RUST_IMAGE": f"docker.io/library/rust:1.96.1@sha256:{self.OTHER_DIGEST}",
            # WI#1083: validate_ci_tool_image_pins now requires this pin too.
            "CI_PG_TLS_KEX_IMAGE": f"docker.io/library/rust:1.96.1-trixie@sha256:{self.OTHER_DIGEST}",
            "CI_GITLEAKS_IMAGE": f"docker.io/zricethezav/gitleaks:v8.30.1@sha256:{self.OTHER_DIGEST}",
            "CI_BUN_IMAGE": f"docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST}",
            "CI_NODE_IMAGE": f"docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST}",
            "CI_DEBIAN_SNAPSHOT": self.SNAPSHOT,
        }
        self.merged = {
            ".worker-candidate": {"image": "docker.io/moby/buildkit:v0.34.1-rootless@sha256:f68752a5a94acfcdad2d07867b7075601a421638e17fc5f28efc1c814d0c4f89"},
            ".worker-scan": {"image": "docker.io/aquasec/trivy:0.76.1@sha256:790fd66d1697395d8693d1acaa1ea702406a20f109b6fc7bac8db623eca6c06c"},
            ".worker-promotion": {"image": "docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b"},
            "rust-test-postgres-integration": {
                "services": [{"name": config.REVIEWED_PG_IMAGE}],
            },
        }

    def write_dockerfile(self, text: str) -> None:
        # The CI_DEBIAN_SNAPSHOT tie also runs here; every fixture carries a
        # matching valued ARG so only the node assertions vary.
        self.dockerfile.write_text(f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n" + text, encoding="utf-8")

    def errors(self):
        errors = []
        with mock.patch.multiple(
            config,
            OPENCODE_DOCKERFILE=self.opencode_dockerfile,
            OPENCODE2_DOCKERFILE=self.opencode2_dockerfile,
            KIMI_DOCKERFILE=self.dockerfile,
            LUNARDEPTH_DOCKERFILE=self.lunardepth_dockerfile,
        ):
            with mock.patch.object(config, "release_snapshot_floor", return_value=None):
                config.validate_ci_tool_image_pins(self.merged, self.variables, errors)
        return errors

    def test_tag_only_ci_node_image_is_caught(self):
        # MR !1618 review GV-3: the trust-sensitive entry is the only check
        # that rejects a tag-only CI_NODE_IMAGE — the node tie above runs
        # only when a digest is present, so a tag silently skips it.
        self.variables["CI_NODE_IMAGE"] = "docker.io/library/node:22-bookworm-slim"
        self.write_dockerfile(
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST} AS builder\n"
        )
        self.assertTrue(
            any(
                "CI_NODE_IMAGE" in error and "digest-pinned" in error
                for error in self.errors()
            )
        )

    def test_matching_digests_pass(self):
        # The real Dockerfile has two node stages (builder + runtime).
        self.write_dockerfile(
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST} AS builder\n"
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST} AS runtime\n"
        )
        self.assertEqual(self.errors(), [])

    def test_digest_mismatch_is_caught(self):
        self.write_dockerfile(
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST[:-1]}0 AS builder\n"
        )
        self.assertTrue(any("CI_NODE_IMAGE digest must match" in error for error in self.errors()))

    def test_two_stage_drift_is_caught(self):
        # MR !1601 review GH-3: builder matches the variable but the runtime
        # stage drifts — only set equality catches this; an any-match
        # comparison (`var_digest in dockerfile_digests`) would accept it.
        self.write_dockerfile(
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST} AS builder\n"
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.OTHER_DIGEST} AS runtime\n"
        )
        self.assertTrue(any("CI_NODE_IMAGE digest must match" in error for error in self.errors()))

    def test_short_form_and_mirror_node_from_are_tied(self):
        # MR !1669 review IK-1: the tie follows the repository's last path
        # segment, so a drifted runtime stage is caught however the node
        # image is spelled — docker.io/node, a mirror path, or bare node.
        for runtime_from in (
            f"FROM docker.io/node:22-bookworm-slim@sha256:{self.OTHER_DIGEST} AS runtime\n",
            f"FROM registry.example/mirror/node:22-bookworm-slim@sha256:{self.OTHER_DIGEST} AS runtime\n",
            f"FROM node:22-bookworm-slim@sha256:{self.OTHER_DIGEST} AS runtime\n",
        ):
            with self.subTest(runtime_from=runtime_from):
                self.write_dockerfile(
                    f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST} AS builder\n"
                    + runtime_from
                )
                self.assertTrue(
                    any("CI_NODE_IMAGE digest must match" in error for error in self.errors()),
                    self.errors(),
                )

    def test_missing_dockerfile_is_caught(self):
        self.assertTrue(any("Dockerfile missing" in error for error in self.errors()))

    def test_no_node_from_is_caught(self):
        self.write_dockerfile(f"FROM docker.io/library/python:3.12@sha256:{self.OTHER_DIGEST}\n")
        self.assertTrue(any("no library/node FROM" in error for error in self.errors()))

    def test_nodejs_named_from_is_caught(self):
        # A non-node image whose name merely starts with "node" must fail
        # closed as "no library/node FROM line", not silently match the tie.
        self.write_dockerfile(f"FROM docker.io/library/nodejs:24@sha256:{self.NODE_DIGEST}\n")
        self.assertTrue(any("no library/node FROM" in error for error in self.errors()))

    def test_tag_only_node_from_is_caught(self):
        self.write_dockerfile("FROM docker.io/library/node:22-bookworm-slim AS builder\n")
        self.assertTrue(any("not pinned" in error for error in self.errors()))

    def test_uppercase_digest_node_from_is_caught(self):
        self.write_dockerfile(
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST.upper()} AS builder\n"
        )
        self.assertTrue(any("not pinned" in error for error in self.errors()))


class DebianSnapshotTieTests(unittest.TestCase):
    """MR !1618 review GV-4 ties CI_DEBIAN_SNAPSHOT to the valued
    ARG DEBIAN_SNAPSHOT in the kimi worker Dockerfile, so the worker-kimi-ts
    lane's python3 comes from the same pinned snapshot the image builds
    with — failing closed like the image ties."""

    NODE_DIGEST = "83f487e0a63425e5b4d146fb5e5be574bcbe1b7b843d3ebafdd95eaf7767a7e5"
    BUN_DIGEST = "9114c058aeae42162ee16dd5084b95fe9473970bb6bcb5b232ab1630f0546895"
    OTHER_DIGEST = "0" * 64
    SNAPSHOT = "20260906T000000Z"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.dockerfile = self.root / "Dockerfile"
        # Sibling fixture: the CI_BUN_IMAGE tie also runs here, so pin a
        # matching opencode Dockerfile to keep the snapshot cases hermetic.
        self.opencode_dockerfile = self.root / "Dockerfile.opencode"
        self.opencode_dockerfile.write_text(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        # Sibling fixture: the opencode2 bun tie (MR !1669 review IK-2) also
        # runs here; patch it too so the tests never read the real file.
        self.opencode2_dockerfile = self.root / "Dockerfile.opencode2"
        self.opencode2_dockerfile.write_text(
            f"FROM docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        self.lunardepth_dockerfile = self.root / "Dockerfile.lunardepth"
        self.lunardepth_dockerfile.write_text(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST} AS builder\n",
            encoding="utf-8",
        )
        self.variables = {
            "CI_LINT_IMAGE": f"docker.io/library/python:3.12@sha256:{self.OTHER_DIGEST}",
            "CI_RUST_IMAGE": f"docker.io/library/rust:1.96.1@sha256:{self.OTHER_DIGEST}",
            # WI#1083: validate_ci_tool_image_pins now requires this pin too.
            "CI_PG_TLS_KEX_IMAGE": f"docker.io/library/rust:1.96.1-trixie@sha256:{self.OTHER_DIGEST}",
            "CI_GITLEAKS_IMAGE": f"docker.io/zricethezav/gitleaks:v8.30.1@sha256:{self.OTHER_DIGEST}",
            "CI_BUN_IMAGE": f"docker.io/oven/bun:debian@sha256:{self.BUN_DIGEST}",
            "CI_NODE_IMAGE": f"docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST}",
            "CI_DEBIAN_SNAPSHOT": self.SNAPSHOT,
        }
        self.merged = {
            ".worker-candidate": {"image": "docker.io/moby/buildkit:v0.34.1-rootless@sha256:f68752a5a94acfcdad2d07867b7075601a421638e17fc5f28efc1c814d0c4f89"},
            ".worker-scan": {"image": "docker.io/aquasec/trivy:0.76.1@sha256:790fd66d1697395d8693d1acaa1ea702406a20f109b6fc7bac8db623eca6c06c"},
            ".worker-promotion": {"image": "docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b"},
            "rust-test-postgres-integration": {
                "services": [{"name": config.REVIEWED_PG_IMAGE}],
            },
        }

    def write_dockerfile(self, text: str) -> None:
        self.dockerfile.write_text(text, encoding="utf-8")

    def node_from(self) -> str:
        return f"FROM docker.io/library/node:22-bookworm-slim@sha256:{self.NODE_DIGEST} AS builder\n"

    def errors(self):
        errors = []
        with mock.patch.multiple(
            config,
            OPENCODE_DOCKERFILE=self.opencode_dockerfile,
            OPENCODE2_DOCKERFILE=self.opencode2_dockerfile,
            KIMI_DOCKERFILE=self.dockerfile,
            LUNARDEPTH_DOCKERFILE=self.lunardepth_dockerfile,
        ):
            with mock.patch.object(config, "release_snapshot_floor", return_value=None):
                config.validate_ci_tool_image_pins(self.merged, self.variables, errors)
        return errors

    def test_matching_snapshot_passes(self):
        # The realistic builder-stage shape: valued ARG, bare redeclaration,
        # and RUN lines referencing ${DEBIAN_SNAPSHOT} (HE-3 pass-side pin).
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "ARG DEBIAN_SNAPSHOT\n"
            + "RUN printf '%s\\n' \\\n"
            + '      "deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT} bookworm main" \\\n'
            + '      "deb https://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT} bookworm-security main" \\\n'
            + "      > /etc/apt/sources.list\n"
        )
        self.assertEqual(self.errors(), [])

    def test_snapshot_mismatch_is_caught(self):
        self.write_dockerfile("ARG DEBIAN_SNAPSHOT=20261001T000000Z\n" + self.node_from())
        self.assertTrue(any("CI_DEBIAN_SNAPSHOT must match" in error for error in self.errors()))

    def test_malformed_snapshot_is_caught(self):
        self.variables["CI_DEBIAN_SNAPSHOT"] = "latest"
        self.write_dockerfile(f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n" + self.node_from())
        self.assertTrue(
            any(
                "CI_DEBIAN_SNAPSHOT" in error and "timestamp" in error
                for error in self.errors()
            )
        )

    def test_missing_arg_is_caught(self):
        self.write_dockerfile(self.node_from())
        self.assertTrue(any("no valued ARG DEBIAN_SNAPSHOT" in error for error in self.errors()))

    def test_two_stage_drift_is_caught(self):
        # A second stage pinning a different snapshot must fail the tie even
        # when the first valued ARG matches (same set-equality hole as GH-3).
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "ARG DEBIAN_SNAPSHOT=20261001T000000Z\n"
            + self.node_from()
        )
        self.assertTrue(any("CI_DEBIAN_SNAPSHOT must match" in error for error in self.errors()))

    def test_lowercase_arg_instruction_is_caught(self):
        # MR !1627 review HE-3: Dockerfile instructions are case-insensitive,
        # so a lowercase stage-level `arg` still steers the build.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "arg DEBIAN_SNAPSHOT=20270101T000000Z\n"
        )
        self.assertTrue(any("CI_DEBIAN_SNAPSHOT must match" in error for error in self.errors()))
        # …while a lowercase ARG carrying the correct value must pass.
        self.write_dockerfile(f"arg DEBIAN_SNAPSHOT={self.SNAPSHOT}\n" + self.node_from())
        self.assertEqual(self.errors(), [])

    def test_indented_arg_is_caught(self):
        # HE-3: an indented divergent ARG was invisible to the column-0 match.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "  ARG DEBIAN_SNAPSHOT=20270101T000000Z\n"
        )
        self.assertTrue(any("CI_DEBIAN_SNAPSHOT must match" in error for error in self.errors()))

    def test_quoted_arg_value_passes(self):
        # HE-3: a quoted correct value must not false-error as a mismatch.
        self.write_dockerfile(
            f'ARG DEBIAN_SNAPSHOT="{self.SNAPSHOT}"\n' + self.node_from()
        )
        self.assertEqual(self.errors(), [])

    def test_hardcoded_snapshot_url_is_caught(self):
        # HE-3: the tie checked the ARG value but not its use — a RUN that
        # hardcodes a snapshot timestamp builds from it regardless of the
        # ARG, even when the hardcoded timestamp equals the pinned value.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN printf '%s\\n' "
            + f'"deb https://snapshot.debian.org/archive/debian/{self.SNAPSHOT}/ bookworm main" '
            + "> /etc/apt/sources.list\n"
        )
        self.assertTrue(
            any("must use ${DEBIAN_SNAPSHOT}" in error for error in self.errors())
        )

    def test_renamed_snapshot_variable_is_caught(self):
        # HE-3: a URL referencing a different variable is equally detached.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN printf '%s\\n' "
            + '"deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOTS}/ bookworm main" '
            + "> /etc/apt/sources.list\n"
        )
        self.assertTrue(
            any("must use ${DEBIAN_SNAPSHOT}" in error for error in self.errors())
        )

    def test_env_override_after_arg_is_caught(self):
        # MR !1644 review HN-6: ENV overrides ARG at build time, so an ENV
        # after the builder's ARG silently detaches the tie from the image.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + f"ENV DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
        )
        self.assertTrue(
            any("DEBIAN_SNAPSHOT references" in error for error in self.errors())
        )

    def test_run_level_snapshot_assignment_is_caught(self):
        # HN-6: a RUN-level shell assignment re-points that RUN's URLs
        # without touching the ARG the tie binds.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN set -eu; DEBIAN_SNAPSHOT=20261001T000000Z; apt-get update\n"
        )
        self.assertTrue(
            any("DEBIAN_SNAPSHOT references" in error for error in self.errors())
        )

    def test_multi_name_arg_is_caught(self):
        # HN-6: a multi-name ARG line hides the pin from the valued-ARG match.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + f"ARG OTHER=1 DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
        )
        self.assertTrue(
            any("DEBIAN_SNAPSHOT references" in error for error in self.errors())
        )

    def test_shell_substituted_snapshot_url_is_caught(self):
        # HN-6: a URL assembled with shell substitution is not a literal
        # ${DEBIAN_SNAPSHOT} reference.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN printf '%s\\n' "
            + '"deb https://snapshot.debian.org/archive/debian/$(echo ${DEBIAN_SNAPSHOT})/ bookworm main" '
            + "> /etc/apt/sources.list\n"
        )
        self.assertTrue(
            any("DEBIAN_SNAPSHOT references" in error for error in self.errors())
        )

    def test_uppercase_snapshot_host_hardcoded_stamp_is_caught(self):
        # HN-6: the host match is case-insensitive, so an upper-case
        # SNAPSHOT.debian.org URL cannot smuggle a hardcoded timestamp past
        # the tie.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN printf '%s\\n' "
            + f'"deb http://SNAPSHOT.debian.org/archive/debian/{self.SNAPSHOT}/ bookworm main" '
            + "> /etc/apt/sources.list\n"
        )
        self.assertTrue(
            any("must use ${DEBIAN_SNAPSHOT}" in error for error in self.errors())
        )

    def test_live_mirror_deb_source_is_caught(self):
        # HN-6: a builder moved back to the live deb.debian.org mirror made
        # the tie vacuous — every apt deb source must be a snapshot URL.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN printf '%s\\n' "
            + '"deb http://deb.debian.org/debian bookworm main" '
            + "> /etc/apt/sources.list\n"
        )
        self.assertTrue(
            any("apt deb sources" in error for error in self.errors())
        )

    def test_bracketed_option_list_source_is_caught(self):
        # MR !1665 review IF-3 (P6): the rule matched only `deb` followed
        # directly by the URL, so an options list smuggled the live mirror
        # past it.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN echo 'deb [trusted=yes] http://deb.debian.org/debian bookworm main' "
            + ">> /etc/apt/sources.list\n"
        )
        self.assertTrue(
            any("apt deb sources" in error for error in self.errors())
        )

    def test_deb_src_source_is_caught(self):
        # IF-3: a deb-src entry is an apt source too.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN echo 'deb-src http://deb.debian.org/debian bookworm main' "
            + ">> /etc/apt/sources.list\n"
        )
        self.assertTrue(
            any("apt deb sources" in error for error in self.errors())
        )

    def test_deb822_uris_source_is_caught(self):
        # IF-3: the Dockerfile deletes debian.sources, but a RUN can write a
        # new deb822 stanza — its URIs line is an apt source.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN printf '%s\\n' 'Types: deb' "
            + "'URIs: http://deb.debian.org/debian' 'Suites: bookworm' "
            + "> /etc/apt/sources.list.d/debian.sources\n"
        )
        self.assertTrue(
            any("apt deb sources" in error for error in self.errors())
        )

    def test_snapshot_sources_with_option_lists_and_deb822_pass(self):
        # IF-3 pass-side pin: the same shapes pointing at the pinned snapshot
        # must stay clean, and a ${DEBIAN_SNAPSHOT} reference inside a
        # bracketed or deb822 URL still counts as a literal reference.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN printf '%s\\n' "
            + '"deb [arch=amd64] https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ bookworm main" '
            + "> /etc/apt/sources.list\n"
            + "RUN printf '%s\\n' 'Types: deb deb-src' "
            + "'URIs: https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/' "
            + "'Suites: bookworm' > /etc/apt/sources.list.d/debian.sources\n"
        )
        self.assertEqual(self.errors(), [])

    def test_plain_http_snapshot_source_is_caught(self):
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN echo 'deb http://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ bookworm main' > /a.list\n"
        )
        self.assertTrue(
            any("must use HTTPS" in error for error in self.errors())
        )

    def test_live_mirror_beside_a_snapshot_source_is_caught(self):
        # MR !1680 review IP-2 (A9): the per-line check excused the whole
        # line once one source was a snapshot, so one RUN line could carry
        # the pinned snapshot AND a live mirror.
        self.write_dockerfile(
            f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n"
            + self.node_from()
            + "RUN echo 'deb https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/ bookworm main' > /a.list "
            + "&& echo 'deb http://deb.debian.org/debian bookworm main' >> /a.list\n"
        )
        self.assertTrue(
            any("apt deb sources" in error for error in self.errors())
        )

    def test_other_apt_schemes_and_spellings_are_caught(self):
        # MR !1680 review IP-2 (A3-A8): the tie only accepted https?://
        # immediately after a case-sensitive `deb`. apt also honours
        # mirror+http, tor+https and file:, the instruction keyword is
        # case-insensitive, deb822 field names are case-insensitive, and a
        # printf-escaped newline separates tokens in the written file.
        newline = chr(92) + "n"
        shapes = {
            "mirror+http": "RUN echo 'deb mirror+http://deb.debian.org/debian bookworm main' > /a.list\n",
            "tor+https": "RUN echo 'deb tor+https://deb.debian.org/debian bookworm main' > /a.list\n",
            "file:": "RUN echo 'deb [trusted=yes] file:/opt/repo ./' > /a.list\n",
            "uppercase DEB": "RUN echo 'DEB http://deb.debian.org/debian bookworm main' > /a.list\n",
            "lowercase deb822 uris:": "RUN echo 'uris: http://deb.debian.org/debian' >> /a.sources\n",
            "printf deb822": (
                "RUN printf 'Types: deb" + newline + "URIs: http://deb.debian.org/debian"
                + newline + "Suites: bookworm' > /a.sources\n"
            ),
            "deb822 snapshot plus live": (
                "RUN echo 'URIs: https://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}/"
                " http://deb.debian.org/debian' >> /a.sources\n"
            ),
        }
        for shape, line in shapes.items():
            with self.subTest(shape=shape):
                self.write_dockerfile(
                    f"ARG DEBIAN_SNAPSHOT={self.SNAPSHOT}\n" + self.node_from() + line
                )
                self.assertTrue(
                    any("apt deb sources" in error for error in self.errors()),
                    f"{shape} produced no apt-source error",
                )


class YamlParseErrorTests(unittest.TestCase):
    """MR !1647 review HP-5: a `!reference` tag anywhere in the CI YAML made
    yaml.safe_load raise a ConstructorError traceback — fail-closed (rc 1)
    but unreadable. The validator now reports one clean ERROR line."""

    def test_load_yaml_reports_unsupported_tags_cleanly(self):
        temporary = tempfile.TemporaryDirectory(dir=ROOT)
        self.addCleanup(temporary.cleanup)
        probe = pathlib.Path(temporary.name) / "probe.yml"
        probe.write_text("job:\n  script: !reference [build, script]\n", encoding="utf-8")
        with self.assertRaises(ValueError) as caught:
            config.load_yaml(probe)
        message = str(caught.exception)
        self.assertIn("probe.yml: cannot parse YAML", message)
        self.assertIn("!reference", message)

    def test_load_yaml_still_requires_a_mapping(self):
        temporary = tempfile.TemporaryDirectory(dir=ROOT)
        self.addCleanup(temporary.cleanup)
        probe = pathlib.Path(temporary.name) / "probe.yml"
        probe.write_text("- just\n- a\n- list\n", encoding="utf-8")
        with self.assertRaises(ValueError) as caught:
            config.load_yaml(probe)
        self.assertIn("must contain a YAML mapping", str(caught.exception))

    def test_cli_returns_a_clean_error_without_a_traceback(self):
        original_load_yaml = config.load_yaml

        # Drive cli() with load_yaml raising the real ValueError shape.
        def raising_load_yaml(path):
            if path == ROOT / ".gitlab" / "ci" / "validate.yml":
                raise ValueError(
                    ".gitlab/ci/validate.yml: cannot parse YAML: could not "
                    "determine a constructor for the tag '!reference'"
                )
            return original_load_yaml(path)

        with (
            mock.patch.object(config, "load_yaml", side_effect=raising_load_yaml),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.cli(), 1)
        output = stderr.getvalue()
        self.assertIn("ERROR: .gitlab/ci/validate.yml: cannot parse YAML", output)
        self.assertIn("!reference", output)
        self.assertNotIn("Traceback", output)


class AdvisoryGateOptionalTests(unittest.TestCase):
    """MR !1658 review IA-9: the release audit's advisory gates must not be
    allow_failure — a root-file `cargo-deny: {allow_failure: true}` turned
    the gate advisory-only while every script pin here stayed green.
    MR !1665 review IF-1/IF-2: the same applies one level down (rule-level
    allow_failure, replaced rules, a job-level when, a deleted or retagged
    gate, a job/rule-level runner tag variable), so the fixture models the
    real shape — .rust-job carrying the pinned tag and the pinned bootstrap
    before_script, .full-validation-context carrying the if-rules plus a
    final when: never, each gate extending both and running exactly its
    pinned script (MR !1680 review IP-1)."""

    GATES = (
        "cargo-deny",
        "satellite-advisory-sweep",
        "lockfile-only-advisory-guard",
        "default-graph-advisory-guard",
    )

    def merged(self) -> dict:
        return {
            ".rust-job": {
                "tags": ["$CI_RUST_RUNNER_TAG"],
                "before_script": list(config.ADVISORY_GATE_BEFORE_SCRIPT),
                "image": copy.deepcopy(config.ADVISORY_GATE_PINNED_VALUES["image"]),
                "cache": copy.deepcopy(config.ADVISORY_GATE_PINNED_VALUES["cache"]),
            },
            ".full-validation-context": {
                "rules": [{"if": "$CI_COMMIT_BRANCH"}, {"when": "never"}]
            },
            **{
                name: {
                    "extends": [".rust-job", ".full-validation-context"],
                    "script": list(config.ADVISORY_GATE_SCRIPTS[name]),
                    "needs": copy.deepcopy(config.ADVISORY_GATE_PINNED_VALUES["needs"]),
                }
                for name in self.GATES
            },
        }

    def errors(self, merged: dict) -> list[str]:
        errors: list[str] = []
        config.validate_advisory_gates_not_optional(merged, errors)
        return errors

    def test_real_shape_passes(self):
        self.assertEqual(self.errors(self.merged()), [])

    def test_gate_inputs_are_pinned(self):
        # IU-1: string-form needs imports both artifacts and dotenv; other
        # jobs, images or caches can replace the checker without editing it.
        shapes = (
            ("needs", ["cargo-metadata"]),
            ("needs", [*config.ADVISORY_GATE_PINNED_VALUES["needs"], "hollow-prep"]),
            ("image", {"name": "docker.io/attacker/rust@sha256:" + "a" * 64}),
            ("cache", [*config.ADVISORY_GATE_PINNED_VALUES["cache"], {
                "key": "hollow-checkers", "paths": [".gitlab/scripts/"], "policy": "pull",
            }]),
        )
        for job_name in self.GATES:
            for key, value in shapes:
                with self.subTest(job=job_name, key=key, value=value):
                    merged = self.merged()
                    merged[job_name][key] = copy.deepcopy(value)
                    self.assertTrue(any(
                        error.startswith(f"{job_name} {key} must be exactly")
                        for error in self.errors(merged)
                    ))

    def test_allow_failure_is_caught_on_every_gate(self):
        for job_name in self.GATES:
            for value in (True, {"exit_codes": [1]}):
                with self.subTest(job=job_name, value=value):
                    merged = self.merged()
                    merged[job_name]["allow_failure"] = value
                    self.assertTrue(
                        any(
                            f"{job_name} must not set allow_failure" in error
                            for error in self.errors(merged)
                        )
                    )

    def test_inherited_allow_failure_is_caught(self):
        # The extends-resolved job is checked: .observational-job carries
        # allow_failure: true (defaults.yml), so extending it is refused too.
        merged = self.merged()
        merged[".observational-job"] = {"allow_failure": True}
        merged["cargo-deny"]["extends"].append(".observational-job")
        self.assertTrue(
            any("cargo-deny must not set allow_failure" in error for error in self.errors(merged))
        )

    def test_gate_shape_variants_are_caught(self):
        # MR !1665 review IF-1/IF-2: each of the 4 gates x 5 shapes left the
        # head's job-level-only guard green (the review's P1-P5 probes).
        for job_name in self.GATES:
            with self.subTest(job=job_name, shape="rule-level allow_failure"):
                merged = self.merged()
                rules = copy.deepcopy(merged[".full-validation-context"]["rules"])
                for rule in rules:
                    if "if" in rule:
                        rule["allow_failure"] = True
                merged[job_name]["rules"] = rules
                self.assertTrue(
                    any(
                        f"{job_name} rules must be exactly" in error
                        for error in self.errors(merged)
                    )
                )
            with self.subTest(job=job_name, shape="rules replaced with when: never"):
                merged = self.merged()
                merged[job_name]["rules"] = [{"when": "never"}]
                self.assertTrue(
                    any(
                        f"{job_name} rules must be exactly" in error
                        for error in self.errors(merged)
                    )
                )
            with self.subTest(job=job_name, shape="gate deleted"):
                merged = self.merged()
                del merged[job_name]
                self.assertTrue(
                    any(
                        f"{job_name} is missing" in error
                        for error in self.errors(merged)
                    )
                )
            with self.subTest(job=job_name, shape="retagged"):
                merged = self.merged()
                merged[job_name]["tags"] = ["untrusted-shell"]
                self.assertTrue(
                    any(
                        f"{job_name} tags must be exactly" in error
                        for error in self.errors(merged)
                    )
                )
            with self.subTest(job=job_name, shape="job-level runner variable"):
                merged = self.merged()
                merged[job_name]["variables"] = {"CI_RUST_RUNNER_TAG": "untrusted-shell"}
                self.assertTrue(
                    any(
                        f"{job_name} must not override a runner tag variable" in error
                        for error in self.errors(merged)
                    )
                )

    def test_job_level_when_is_caught(self):
        merged = self.merged()
        merged["cargo-deny"]["when"] = "manual"
        self.assertTrue(
            any("cargo-deny must not set a job-level when" in error for error in self.errors(merged))
        )

    def test_template_rule_carrying_more_than_if_is_caught(self):
        merged = self.merged()
        merged[".full-validation-context"]["rules"][0]["allow_failure"] = True
        errors = self.errors(merged)
        self.assertTrue(
            any(".full-validation-context rules may carry only `if`" in error for error in errors)
        )

    def test_template_without_rules_fails_closed(self):
        merged = self.merged()
        del merged[".full-validation-context"]["rules"]
        self.assertTrue(
            any(".full-validation-context must define rules" in error for error in self.errors(merged))
        )

    def test_rule_level_runner_tag_variable_is_caught(self):
        # IF-2: a rules:variables entry also overrides the pipeline variable
        # for the job that matches the rule — pinned on a non-gate job so
        # only the variable refusal fires.
        merged = self.merged()
        merged["some-job"] = {
            "script": ["true"],
            "rules": [
                {"if": "$CI_COMMIT_BRANCH", "variables": {"CI_LINT_RUNNER_TAG": "untrusted-shell"}}
            ],
        }
        errors = self.errors(merged)
        self.assertTrue(
            any("some-job must not override a runner tag variable" in error for error in errors)
        )

    def test_benign_job_variables_pass(self):
        # Only the runner tag names are refused at job/rule level; other
        # job-level variables on a non-gate job (the real tree sets several)
        # stay fine.
        merged = self.merged()
        merged["worker-scan-lane"] = {"variables": {"TRIVY_NO_PROGRESS": "true"}}
        self.assertEqual(self.errors(merged), [])
        # MR !1680 review IP-1: the gates themselves carry NO job-level
        # variables — a variable can hollow out a gate, so the same benign
        # variable on a gate is refused by the key-set pin.
        merged = self.merged()
        merged["cargo-deny"]["variables"] = {"TRIVY_NO_PROGRESS": "true"}
        self.assertTrue(
            any(
                "cargo-deny must not carry job keys" in error
                for error in self.errors(merged)
            )
        )

    def test_gate_that_never_runs_its_checker_is_caught(self):
        # MR !1680 review IP-1 (run-135): a gate that never runs its checker
        # is as optional as an allow_failure one. 4 gates x 6 shapes, each
        # left the head's mention-only script pin green (probes Q1-Q5).
        for job_name in self.GATES:
            checker = config.ADVISORY_GATE_SCRIPTS[job_name][-1]
            shapes = {
                "job before_script exit 0": lambda merged, name: merged[name].update(
                    {"before_script": ["exit 0"]}
                ),
                "exit 0 as first script line": lambda merged, name: merged[name].update(
                    {"script": ["exit 0", *config.ADVISORY_GATE_SCRIPTS[name]]}
                ),
                "checker || true": lambda merged, name: merged[name].update(
                    {
                        "script": [
                            *config.ADVISORY_GATE_SCRIPTS[name][:-1],
                            f"{checker} || true",
                        ]
                    }
                ),
                "echoed checker": lambda merged, name: merged[name].update(
                    {
                        "script": [
                            *config.ADVISORY_GATE_SCRIPTS[name][:-1],
                            f"echo {checker}",
                        ]
                    }
                ),
                "template before_script exit 0": lambda merged, name: merged[
                    ".rust-job"
                ].update(
                    {"before_script": [*config.ADVISORY_GATE_BEFORE_SCRIPT, "exit 0"]}
                ),
                "job-level hooks": lambda merged, name: merged[name].update(
                    {"hooks": {"pre_get_sources_script": ["exit 0"]}}
                ),
            }
            for shape, mutate in shapes.items():
                with self.subTest(job=job_name, shape=shape):
                    merged = self.merged()
                    mutate(merged, job_name)
                    self.assertTrue(
                        any(
                            error.startswith(f"{job_name} ")
                            for error in self.errors(merged)
                        ),
                        f"{job_name} / {shape} produced no gate-named error",
                    )

    def test_root_file_cargo_deny_override_is_caught(self):
        # IA-9: the review's exact probe — one root-file line makes the
        # release audit's gate advisory-only.
        original_load_yaml = config.load_yaml

        def load_with_root_override(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab-ci.yml":
                loaded["cargo-deny"] = {"allow_failure": True}
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_root_override),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("cargo-deny must not set allow_failure", stderr.getvalue())


class CacheTrustTests(unittest.TestCase):
    """IU-3: exercise cache policy against the actual merged CI definitions."""

    def setUp(self):
        self.merged = {}
        for include in config.EXPECTED_INCLUDES:
            self.merged = config.merge_ci_hashes(
                self.merged, config.load_yaml(ROOT / include.lstrip("/"))
            )
        self.merged = config.merge_ci_hashes(self.merged, config.load_yaml(config.ROOT_CONFIG))

    def errors(self, merged):
        errors = []
        config.validate_cache_trust(merged, errors)
        return errors

    def test_real_cache_policy_passes(self):
        self.assertEqual(self.errors(self.merged), [])

    def test_validation_jobs_cannot_write_caches(self):
        for name in ("rust-check-postgres", "rust-check-libsql", "rust-test-lib"):
            for policy in ("push", "pull-push", "$CACHE_POLICY", None):
                with self.subTest(job=name, policy=policy):
                    merged = copy.deepcopy(self.merged)
                    cache = {"key": "rust-1.96.1-sccache", "paths": [".ci-cache/sccache/"]}
                    if policy is not None:
                        cache["policy"] = policy
                    merged[name]["cache"] = cache
                    self.assertIn(
                        f"{name} validation caches must be fixed pull-only", self.errors(merged)
                    )

    def test_inherited_writer_is_caught_on_the_effective_job(self):
        self.merged[".extra-cache"] = {"cache": {
            "key": "rust-1.96.1-sccache", "paths": [".ci-cache/sccache/"], "policy": "push",
        }}
        self.merged["rust-check-postgres"]["extends"].append(".extra-cache")
        self.assertIn(
            "rust-check-postgres validation caches must be fixed pull-only",
            self.errors(self.merged),
        )

    def test_default_and_deprecated_global_writers_are_caught(self):
        cache = {"key": "shared", "paths": [".ci-cache/sccache/"], "policy": "push"}
        self.merged["default"]["cache"] = cache
        self.assertIn("default validation caches must be fixed pull-only", self.errors(self.merged))
        del self.merged["default"]["cache"]
        self.merged["cache"] = cache
        self.assertIn(
            "top-level cache is not allowed; declare caches on job templates",
            self.errors(self.merged),
        )

    def test_cache_namespaces_cannot_be_unprotected(self):
        for name in (".rust-job", "rust-cache-refresh"):
            for value in (True, "$UNPROTECT_CACHE"):
                with self.subTest(job=name, value=value):
                    merged = copy.deepcopy(self.merged)
                    merged[name]["cache"][-1]["unprotect"] = value
                    self.assertIn(
                        f"{name} must not use cache:unprotect; keep protected caches separate",
                        self.errors(merged),
                    )

    def test_writer_predicate_cannot_add_an_mr_route(self):
        # These still contain every fragment the old substring guard required.
        condition = self.merged["rust-cache-refresh"]["rules"][0]["if"]
        for bypass in (
            condition + ' || $CI_PIPELINE_SOURCE == "merge_request_event"',
            condition.replace(" && ", " || "),
        ):
            with self.subTest(condition=bypass):
                merged = copy.deepcopy(self.merged)
                merged["rust-cache-refresh"]["rules"][0]["if"] = bypass
                merged["rust-check-default"]["rules"][0]["if"] = bypass
                self.assertIn(
                    "rust-cache-refresh rules must be exactly the protected default-branch push gate",
                    self.errors(merged),
                )

    def test_writer_variables_cannot_spoof_the_push_context(self):
        self.merged["rust-cache-refresh"]["variables"] = {"CI_PIPELINE_SOURCE": "push"}
        self.assertIn(
            "rust-cache-refresh must not override variables used by its protected push gate",
            self.errors(self.merged),
        )

    def test_writer_must_exist_with_fixed_policies(self):
        for policy in ("pull", "$CACHE_POLICY"):
            with self.subTest(policy=policy):
                merged = copy.deepcopy(self.merged)
                merged["rust-cache-refresh"]["cache"][-1]["policy"] = policy
                self.assertIn(
                    "rust-cache-refresh must declare fixed pull-push caches", self.errors(merged)
                )
        del self.merged["rust-cache-refresh"]
        self.assertIn(
            "rust-cache-refresh must declare fixed pull-push caches", self.errors(self.merged)
        )

    def test_truncated_cache_inheritance_fails_closed(self):
        self.merged["cache-probe"] = {"extends": ".cache-parent-0", "script": ["true"]}
        for index in range(config.EXTENDS_DEPTH_BUDGET + 1):
            self.merged[f".cache-parent-{index}"] = {"extends": f".cache-parent-{index + 1}"}
        self.assertIn(
            "cache-probe cache trust cannot validate a truncated extends chain",
            self.errors(self.merged),
        )

    def test_validation_can_disable_caching(self):
        for value in ([], None):
            with self.subTest(cache=value):
                self.merged["rust-check-postgres"]["cache"] = value
                self.assertEqual(self.errors(self.merged), [])


class WorkerTsLaneTests(unittest.TestCase):
    """MR !1601 review GH-2: the worker TS lanes must be pinned — existence,
    the merge_request_event rule, the tied image variable, and (MR !1644
    review HN-5) the exact script, taken from config.WORKER_TS_LANE_SCRIPTS
    so the fixtures always match the pinned tuple; the real-tree binding is
    main() running this validator over the checked-in validate.yml."""

    LANES = ("worker-kimi-ts", "worker-opencode-ts")

    def lane(self, job_name: str) -> dict:
        image_variable, script = config.WORKER_TS_LANE_SCRIPTS[job_name]
        return {
            "stage": "validate",
            "needs": [],
            "image": {"name": image_variable, "entrypoint": [""]},
            "tags": ["$CI_LINT_RUNNER_TAG"],
            "rules": [
                {"if": '$CI_PIPELINE_SOURCE == "merge_request_event"'},
                {"if": '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_BRANCH'},
                {"when": "never"},
            ],
            "script": list(script),
        }

    def variables(self, extra: dict | None = None) -> dict:
        # The canonical runner tag values (IA-9): every top-level variables
        # fixture must carry them so the tag pin sees the real-tree shape.
        values = {"CI_LINT_RUNNER_TAG": "lint", "CI_RUST_RUNNER_TAG": "rust-x86_64"}
        if extra:
            values.update(extra)
        return values

    def merged(self) -> dict:
        # Every pinned TS lane gets the same fixture shape, so the per-lane
        # loops below cover a newly pinned lane without a test edit.
        merged = {name: self.lane(name) for name in config.WORKER_TS_LANE_SCRIPTS}
        merged["variables"] = self.variables()
        return merged

    def errors(self, merged: dict) -> list[str]:
        errors: list[str] = []
        config.validate_worker_ts_lanes(merged, errors)
        return errors

    def test_valid_shape_passes(self):
        self.assertEqual(self.errors(self.merged()), [])

    def test_missing_needs_is_caught(self):
        # IX-2 (MR !1691 run-137): a lane moved to a later stage without
        # needs: [] receives every earlier-stage job's dotenv variables
        # (NODE_OPTIONS, BUN_OPTIONS) and artifacts.
        for job_name in config.WORKER_TS_LANE_SCRIPTS:
            with self.subTest(job=job_name):
                merged = self.merged()
                del merged[job_name]["needs"]
                merged[job_name]["stage"] = "check"
                self.assertTrue(
                    any(
                        job_name in error and "needs: []" in error
                        for error in self.errors(merged)
                    ),
                    self.errors(merged),
                )

    def test_job_level_execution_overrides_are_caught(self):
        # HP-1: the script can remain byte-identical while its environment
        # skips tests, exits Node immediately, or replaces npm's shell.
        overrides = (
            ("variables", {"NODE_OPTIONS": "--test-skip-pattern=."}),
            ("variables", {"NODE_OPTIONS": "--import=data:text/javascript,process.exit(0)"}),
            ("variables", {"npm_config_script_shell": "/bin/true"}),
            ("parallel", {"matrix": [{"NODE_OPTIONS": ["--test-only"]}]}),
            ("hooks", {"pre_get_sources_script": ["git config --global core.hooksPath /tmp/hooks"]}),
        )
        for job_name in self.LANES:
            for key, value in overrides:
                for inherited in (False, True):
                    with self.subTest(job=job_name, key=key, value=value, inherited=inherited):
                        merged = self.merged()
                        override = {key: copy.deepcopy(value)}
                        if inherited:
                            merged[".execution-parent"] = override
                            merged[job_name]["extends"] = ".execution-parent"
                        else:
                            merged[job_name].update(override)
                        self.assertTrue(any(
                            f"{job_name} must not set job keys ['{key}']" in error
                            for error in self.errors(merged)
                        ))

    def test_other_job_keywords_require_review(self):
        # The allowlist deliberately requires review even for currently
        # harmless values; it is not a blacklist of known variable names.
        for job_name in self.LANES:
            for key, value in (
                ("variables", {}), ("variables", None), ("hooks", {}),
                ("after_script", ["true"]), ("timeout", "1m"),
                ("retry", 1), ("inherit", {"variables": False}),
            ):
                with self.subTest(job=job_name, key=key, value=value):
                    merged = self.merged()
                    merged[job_name][key] = value
                    self.assertTrue(any(
                        f"{job_name} must not set job keys ['{key}']" in error
                        for error in self.errors(merged)
                    ))

    def test_runner_tags_must_match_in_both_lanes(self):
        for job_name in self.LANES:
            for override in (
                {}, {"tags": None}, {"tags": []},
                {"tags": ["unavailable-runner"]},
                {"tags": ["$CI_LINT_RUNNER_TAG", "extra-runner-tag"]},
                {"tags": "$CI_LINT_RUNNER_TAG"},
            ):
                for inherited in (False, True):
                    with self.subTest(job=job_name, override=override, inherited=inherited):
                        merged = self.merged()
                        del merged[job_name]["tags"]
                        if inherited:
                            merged[".runner-parent"] = copy.deepcopy(override)
                            merged[job_name]["extends"] = ".runner-parent"
                        else:
                            merged[job_name].update(override)
                        self.assertTrue(any(
                            f"{job_name} tags must be exactly ['$CI_LINT_RUNNER_TAG']" in error
                            for error in self.errors(merged)
                        ))

    def test_allowed_job_keys_can_be_inherited(self):
        # Inspect the resolved job, not the raw `extends` keyword; allowed
        # defaults and the canonical runner tag remain valid in a parent.
        for job_name in self.LANES:
            with self.subTest(job=job_name):
                merged = self.merged()
                merged[".worker-template"] = merged[job_name]
                merged[".worker-template"].update({
                    "before_script": [], "allow_failure": False, "when": "on_success",
                })
                merged[job_name] = {"extends": ".worker-template"}
                self.assertEqual(self.errors(merged), [])

    def test_kimi_certificate_directory_precedes_node_bootstrap(self):
        script = config.load_yaml(ROOT / ".gitlab/ci/validate.yml")["worker-kimi-ts"]["script"]
        self.assertEqual(script[0], "mkdir -p /etc/ssl/certs")
        self.assertIn('writeFileSync("/etc/ssl/certs/ca-certificates.crt"', script[1])
        self.assertEqual(script[:2], list(config.WORKER_TS_LANE_SCRIPTS["worker-kimi-ts"][1][:2]))

    def test_main_rejects_job_level_execution_override(self):
        original_load_yaml = config.load_yaml
        for job_name in self.LANES:
            with self.subTest(job=job_name):
                def load_with_override(path):
                    loaded = original_load_yaml(path)
                    if path == ROOT / ".gitlab/ci/validate.yml":
                        loaded[job_name]["variables"] = {"NODE_OPTIONS": "--test-only"}
                    return loaded

                with (
                    mock.patch.object(config, "load_yaml", side_effect=load_with_override),
                    mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
                ):
                    self.assertEqual(config.main(), 1)
                self.assertIn(
                    f"{job_name} must not set job keys ['variables']", stderr.getvalue()
                )

    def test_missing_kimi_lane_is_caught(self):
        merged = self.merged()
        del merged["worker-kimi-ts"]
        self.assertTrue(any("worker-kimi-ts job missing" in error for error in self.errors(merged)))

    def test_missing_opencode_lane_is_caught(self):
        merged = self.merged()
        del merged["worker-opencode-ts"]
        self.assertTrue(any("worker-opencode-ts job missing" in error for error in self.errors(merged)))

    def test_missing_opencode2_lane_is_caught(self):
        merged = self.merged()
        del merged["worker-opencode2-ts"]
        self.assertTrue(any("worker-opencode2-ts job missing" in error for error in self.errors(merged)))

    def test_never_rules_are_caught(self):
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"] = [{"when": "never"}]
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_mr_rule_when_never_is_caught(self):
        # MR !1618 review GV-1: the MR rule exists but disables the lane.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"][0]["when"] = "never"
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_mr_rule_when_manual_is_caught(self):
        # GV-1: a manual MR rule runs the lane only on demand — it cannot gate.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"][0]["when"] = "manual"
        merged["worker-kimi-ts"]["rules"][0]["allow_failure"] = False
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_job_level_allow_failure_is_caught(self):
        # GV-1: an allowed-to-fail lane runs on MRs but cannot gate.
        merged = self.merged()
        merged["worker-kimi-ts"]["allow_failure"] = True
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_shadowing_unconditional_never_is_caught(self):
        # GV-1: first match wins — an unconditional rule before the MR rule
        # shadows it, so the lane never runs on MRs.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"].insert(0, {"when": "never"})
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_job_level_when_manual_is_caught(self):
        # MR !1627 review HE-1 (R1): the MR rule carries no `when`, so a
        # job-level `when: manual` inherits into it — the lane never runs
        # unless clicked, even with allow_failure: false.
        merged = self.merged()
        merged["worker-kimi-ts"]["when"] = "manual"
        merged["worker-kimi-ts"]["allow_failure"] = False
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_job_level_when_never_is_caught(self):
        merged = self.merged()
        merged["worker-kimi-ts"]["when"] = "never"
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_catch_all_shadow_rule_is_caught(self):
        # HE-1 (R2): an always-true `if` rule placed first shadows the MR
        # rule; the substring check could not see it.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"].insert(
            0, {"if": "$CI_PIPELINE_SOURCE", "when": "never"}
        )
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_exists_shadow_rule_is_caught(self):
        # HE-1 (R2): same shadow via exists: — .gitlab-ci.yml always exists.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"].insert(
            0, {"exists": [".gitlab-ci.yml"], "when": "never"}
        )
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_changes_shadow_rule_is_caught(self):
        # HE-1 (R2): same shadow via changes: — **/* matches every push/MR.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"].insert(
            0, {"changes": ["**/*"], "when": "never"}
        )
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_inverted_mr_predicate_is_caught(self):
        # HE-1 (R3): the substring "merge_request_event" is still present,
        # but the lane then runs on everything EXCEPT merge requests.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"][0]["if"] = (
            '$CI_PIPELINE_SOURCE != "merge_request_event"'
        )
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_narrowed_mr_predicate_is_caught(self):
        # HE-1 (R3): an &&-narrowed predicate no longer matches every MR.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"][0]["if"] = (
            '$CI_PIPELINE_SOURCE == "merge_request_event" '
            '&& $CI_MERGE_REQUEST_TARGET_BRANCH_NAME == "no-such"'
        )
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_mr_rule_extra_keys_are_caught(self):
        # HE-1: the first rule must be the plain MR predicate; an extra
        # changes:/exists: key can narrow or shadow it.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"][0]["changes"] = ["kimicode4lunarwing/**"]
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_mr_predicate_spacing_and_quotes_normalised(self):
        # Formatting variants of the canonical predicate still pass.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"][0]["if"] = (
            "$CI_PIPELINE_SOURCE=='merge_request_event'"
        )
        self.assertEqual(self.errors(merged), [])

    def test_trailing_space_inside_mr_predicate_quotes_is_caught(self):
        # MR !1644 review HN-1: the squash-and-compare check deleted
        # whitespace inside the quoted literal, so `"merge_request_event "`
        # passed while GitLab compares the literal exactly — the rule then
        # never matches an MR pipeline and the lane silently drops out.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"][0]["if"] = (
            '$CI_PIPELINE_SOURCE == "merge_request_event "'
        )
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_space_inside_mr_predicate_literal_is_caught(self):
        # HN-1: same hole, whitespace in the middle of the literal.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"][0]["if"] = (
            '$CI_PIPELINE_SOURCE == "merge_request _event"'
        )
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_nbsp_inside_mr_predicate_quotes_is_caught(self):
        # HN-1: a non-breaking space inside the quotes is literal too.
        merged = self.merged()
        merged["worker-kimi-ts"]["rules"][0]["if"] = (
            '$CI_PIPELINE_SOURCE == "merge_request_event "'
        )
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_only_except_are_caught(self):
        # HE-1: only/except bypass the rules walk entirely.
        merged = self.merged()
        merged["worker-kimi-ts"]["only"] = ["merge_requests"]
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_extends_observational_job_is_caught(self):
        # HE-1 (R4): extending .observational-job (defaults.yml) inherits
        # allow_failure: true — the lane runs on MRs but cannot gate.
        merged = self.merged()
        merged[".observational-job"] = {
            "allow_failure": True,
            "rules": [{"if": '$CI_PIPELINE_SOURCE == "schedule"'}, {"when": "never"}],
        }
        merged["worker-kimi-ts"]["extends"] = ".observational-job"
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_extends_inherited_when_manual_is_caught(self):
        merged = self.merged()
        merged[".manual-parent"] = {"when": "manual"}
        merged["worker-kimi-ts"]["extends"] = ".manual-parent"
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_extends_job_keys_win(self):
        # GitLab merge semantics: the job's own keys override the parent's,
        # so an explicit allow_failure: false undoes the inherited one.
        merged = self.merged()
        merged[".observational-job"] = {"allow_failure": True}
        merged["worker-kimi-ts"]["extends"] = ".observational-job"
        merged["worker-kimi-ts"]["allow_failure"] = False
        self.assertEqual(self.errors(merged), [])

    def test_last_listed_parent_wins(self):
        # GitLab multi-parent merge is a reverse deep merge: keys from the
        # last listed parent override earlier parents.
        merged = self.merged()
        merged[".gating"] = {"allow_failure": False}
        merged[".observational"] = {"allow_failure": True}
        merged["worker-kimi-ts"]["extends"] = [".gating", ".observational"]
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))
        merged["worker-kimi-ts"]["extends"] = [".observational", ".gating"]
        self.assertEqual(self.errors(merged), [])

    def test_extends_self_cycle_still_applies_parent_keys(self):
        # A cyclic extends chain must terminate (depth-bounded), surface
        # the parent's gating keys, and — since HP-2/HN-3 — carry the
        # truncation sentinel so the lane fails closed.
        merged = self.merged()
        merged[".loopy"] = {"extends": ".loopy", "allow_failure": True}
        merged["worker-kimi-ts"]["extends"] = ".loopy"
        errors = self.errors(merged)
        self.assertTrue(any("merge_request_event" in error for error in errors))
        self.assertTrue(any("depth budget" in error for error in errors))

    def test_needs_dependency_is_caught(self):
        # HE-1/HE-2: a non-empty needs can hold the lane behind a manual or
        # absent job; the lanes must keep needs: [].
        merged = self.merged()
        merged["worker-kimi-ts"]["needs"] = [{"job": "ci-config", "artifacts": False}]
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_before_script_is_caught(self):
        # HE-2: a before_script can neutralise anything before the pinned
        # commands run (e.g. before_script: [exit 0]).
        merged = self.merged()
        merged["worker-kimi-ts"]["before_script"] = ["exit 0"]
        self.assertTrue(any("before_script" in error for error in self.errors(merged)))

    def test_image_entrypoint_override_is_caught(self):
        # HE-2: image.entrypoint: ["/bin/true"] would run nothing at all;
        # [""] (the real tree's value) stays accepted.
        merged = self.merged()
        merged["worker-kimi-ts"]["image"]["entrypoint"] = ["/bin/true"]
        self.assertTrue(any("entrypoint" in error for error in self.errors(merged)))

    def test_commented_out_fragment_is_caught(self):
        # HE-2: the substring check accepted a fragment inside a comment.
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            "# npm test" if command == "npm test" else command
            for command in merged["worker-kimi-ts"]["script"]
        ]
        self.assertTrue(any("npm test" in error for error in self.errors(merged)))

    def test_true_or_prefixed_fragment_is_caught(self):
        # HE-2: `true || npm test` contains the fragment but never runs it.
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            "true || npm test" if command == "npm test" else command
            for command in merged["worker-kimi-ts"]["script"]
        ]
        self.assertTrue(any("npm test" in error for error in self.errors(merged)))

    def test_or_true_suffixed_fragment_is_caught(self):
        # HE-2: `npm test || true` runs the suite but cannot fail the lane.
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            "npm test || true" if command == "npm test" else command
            for command in merged["worker-kimi-ts"]["script"]
        ]
        self.assertTrue(any("npm test" in error for error in self.errors(merged)))

    def test_echoed_fragment_is_caught(self):
        # HE-2: `echo npm test` contains the fragment but runs nothing.
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            "echo npm test" if command == "npm test" else command
            for command in merged["worker-kimi-ts"]["script"]
        ]
        self.assertTrue(any("npm test" in error for error in self.errors(merged)))

    def test_trailing_args_change_the_pinned_script(self):
        # MR !1644 review HN-5 (inverts the HE-2 acceptance): the fragment
        # pin accepted `npm test -- --test-name-pattern=NO_SUCH_TEST`, which
        # runs nothing. The script must equal the pinned tuple line for
        # line, so trailing args now fail.
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            "npm test -- --grep worker" if command == "npm test" else command
            for command in merged["worker-kimi-ts"]["script"]
        ]
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_folded_multi_line_command_is_caught(self):
        # HN-5 (inverts the HE-2 acceptance): folding `npm test` into the
        # previous line's YAML string changes the effective script.
        merged = self.merged()
        script = merged["worker-kimi-ts"]["script"]
        index = script.index("npm test")
        script[index - 1] = script[index - 1] + "\nnpm test"
        del script[index]
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_prepended_exit_0_is_caught(self):
        # HN-5: `- exit 0` as the first script line has the same effect as
        # the banned before_script — the pinned commands never run.
        merged = self.merged()
        merged["worker-kimi-ts"]["script"].insert(0, "exit 0")
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_backgrounded_npm_test_is_caught(self):
        # HN-5: `npm test &` runs the suite concurrently and cannot gate.
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            "npm test &" if command == "npm test" else command
            for command in merged["worker-kimi-ts"]["script"]
        ]
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_set_plus_e_and_trailing_true_is_caught(self):
        # HN-5: `set +e` up front and a trailing `true` neutralise failures.
        merged = self.merged()
        script = merged["worker-kimi-ts"]["script"]
        script.insert(0, "set +e")
        script.append("true")
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_dropped_sources_removal_line_is_caught(self):
        # HN-5: deleting the debian.sources removal lets the live mirror's
        # newer python3 win, silently undoing the GV-4 snapshot pin.
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            command
            for command in merged["worker-kimi-ts"]["script"]
            if "debian.sources" not in command
        ]
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_extra_live_mirror_deb_entry_is_caught(self):
        # HN-5: an extra live-mirror deb entry in the printf re-adds the
        # live mirror alongside the snapshot pins.
        merged = self.merged()
        script = merged["worker-kimi-ts"]["script"]
        index = next(
            i for i, command in enumerate(script) if command.startswith("printf")
        )
        script[index] = script[index].replace(
            " > /etc/apt/sources.list",
            ' "deb http://deb.debian.org/debian bookworm main" > /etc/apt/sources.list',
        )
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_dropped_opencode_bun_test_lines_are_caught(self):
        # HN-5 (pre-existing gap): the opencode lane's five bun self-test
        # lines could be deleted without tripping the fragment pins.
        merged = self.merged()
        merged["worker-opencode-ts"]["script"] = [
            command
            for command in merged["worker-opencode-ts"]["script"]
            if not command.startswith("bun scripts/")
        ]
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_real_lanes_match_the_pinned_scripts(self):
        # HN-5: the pinned tuples must equal the checked-in validate.yml
        # lanes, so a lane edit without a tuple update fails here (and in
        # ci-config via main()).
        merged = {}
        for include in config.EXPECTED_INCLUDES:
            merged.update(config.load_yaml(ROOT / include.lstrip("/")))
        self.assertEqual(self.errors(merged), [])

    def test_retry_less_apt_provisioning_is_caught(self):
        # HE-4/HN-8: the lane cannot bypass the retry helper with retry-less
        # inline apt-get, whether both halves or only install lose the options.
        provisioning = next(
            i
            for i, command in enumerate(self.merged()["worker-kimi-ts"]["script"])
            if "ci-apt-with-retry.sh" in command
        )
        variants = (
            "apt-get update && apt-get install -y --no-install-recommends python3",
            "apt-get -o Acquire::Retries=5 -o Acquire::http::Timeout=60 update && "
            "apt-get install -y --no-install-recommends python3",
        )
        for command in variants:
            with self.subTest(command=command):
                merged = self.merged()
                merged["worker-kimi-ts"]["script"][provisioning] = command
                self.assertTrue(
                    any("exactly the pinned commands" in error for error in self.errors(merged))
                )

    def test_main_runs_the_lane_validator(self):
        # MR !1618 review GV-2: every unit test above calls the validator
        # directly, so deleting the main() call passed the whole suite.
        # MR !1627 review HE-7: also assert main()'s return value so an
        # erroring validator cannot pass this pin unnoticed.
        with mock.patch.object(config, "validate_worker_ts_lanes") as lane_check:
            self.assertEqual(config.main(), 0)
        lane_check.assert_called_once()

    def test_wrong_image_variable_is_caught(self):
        merged = self.merged()
        merged["worker-kimi-ts"]["image"]["name"] = "$CI_BUN_IMAGE"
        self.assertTrue(any("CI_NODE_IMAGE" in error for error in self.errors(merged)))

    def test_missing_python3_provisioning_is_caught(self):
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            command
            for command in merged["worker-kimi-ts"]["script"]
            if "python3" not in command
        ]
        self.assertTrue(any("python3" in error for error in self.errors(merged)))

    def test_missing_snapshot_provisioning_is_caught(self):
        # MR !1618 review GV-4: reverting the lane's python3 source to the
        # live deb.debian.org mirror must fail the (now exact-script) pin.
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            command
            for command in merged["worker-kimi-ts"]["script"]
            if "snapshot.debian.org" not in command
        ]
        self.assertTrue(any("snapshot.debian.org" in error for error in self.errors(merged)))

    def test_missing_npm_test_fragment_is_caught(self):
        merged = self.merged()
        merged["worker-kimi-ts"]["script"] = [
            command for command in merged["worker-kimi-ts"]["script"] if command != "npm test"
        ]
        self.assertTrue(any("npm test" in error for error in self.errors(merged)))

    def test_missing_bun_install_fragment_is_caught(self):
        merged = self.merged()
        merged["worker-opencode-ts"]["script"] = [
            command
            for command in merged["worker-opencode-ts"]["script"]
            if "bun install" not in command
        ]
        self.assertTrue(any("bun install" in error for error in self.errors(merged)))

    def test_reordered_script_lines_are_caught(self):
        # HP-3: an order-insensitive comparison would accept a reorder, but
        # the snapshot sources must be rewritten BEFORE apt-get update runs.
        for job_name in self.LANES:
            with self.subTest(job=job_name):
                merged = self.merged()
                script = merged[job_name]["script"]
                script[0], script[1] = script[1], script[0]
                self.assertTrue(
                    any("exactly the pinned commands" in error for error in self.errors(merged))
                )

    def test_script_as_a_single_string_is_caught(self):
        # HP-3: GitLab also accepts a string script; dropping the
        # isinstance(script, list) guard would compare it against the
        # list. A non-iterable script (e.g. `script: 5`) must fail with a
        # validator error, not crash the guard-less comparison.
        for job_name in self.LANES:
            for script in ("\n".join(self.lane(job_name)["script"]), 5):
                with self.subTest(job=job_name, script=script):
                    merged = self.merged()
                    merged[job_name]["script"] = script
                    self.assertTrue(
                        any(
                            "exactly the pinned commands" in error
                            for error in self.errors(merged)
                        )
                    )

    def test_other_variable_in_mr_predicate_is_caught(self):
        # HP-3: only $CI_PIPELINE_SOURCE is the MR predicate's left
        # operand; dropping that check accepts any variable compared
        # against the "merge_request_event" literal.
        for job_name in self.LANES:
            with self.subTest(job=job_name):
                merged = self.merged()
                merged[job_name]["rules"][0] = {
                    "if": '$CI_MERGE_REQUEST_IID == "merge_request_event"'
                }
                self.assertTrue(
                    any("must run on merge_request_event" in error for error in self.errors(merged))
                )

    def test_root_file_job_override_is_merged_last(self):
        # HP-2: GitLab merges the root file OVER the includes, so a root
        # worker-kimi-ts entry is the effective job. Root-first merging
        # hid the override behind validate.yml's pinned block.
        original_load_yaml = config.load_yaml

        def load_with_root_override(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab-ci.yml":
                loaded["worker-kimi-ts"] = {"script": ["exit 0"]}
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_root_override),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("worker-kimi-ts script must be exactly the pinned commands", stderr.getvalue())

    def test_root_file_variables_override_is_caught(self):
        # HP-2: the root file's top-level variables win over the includes
        # in GitLab; collect_variables must apply the same precedence so a
        # root-file CI_NODE_IMAGE override fails the digest pin instead of
        # passing unseen.
        original_load_yaml = config.load_yaml

        def load_with_root_variables(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab-ci.yml":
                loaded.setdefault("variables", {})["CI_NODE_IMAGE"] = (
                    "docker.io/library/node:22-bookworm-slim"
                )
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_root_variables),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("CI_NODE_IMAGE", stderr.getvalue())

    def test_default_before_script_is_caught(self):
        # HP-2: a default before_script/hooks is inherited by every job —
        # including both lanes — and shares the pinned script's shell.
        for key, value in (
            ("before_script", ["export NODE_OPTIONS=--test-only"]),
            ("hooks", {"pre_get_sources_script": ["true"]}),
        ):
            with self.subTest(key=key):
                merged = self.merged()
                merged["default"] = {key: value}
                self.assertTrue(any(f"default.{key}" in error for error in self.errors(merged)))

    def test_global_lane_bypass_variables_are_caught(self):
        # Run-121 HP-2 reminder: a top-level NODE_OPTIONS or npm_config_*
        # reaches every job, including both lanes; npm reads the prefix
        # case-insensitively.
        merged = self.merged()
        merged["variables"] = self.variables({"GIT_STRATEGY": "fetch"})
        self.assertEqual(self.errors(merged), [])
        for name in ("NODE_OPTIONS", "npm_config_script_shell", "NPM_CONFIG_SCRIPT_SHELL"):
            with self.subTest(name=name):
                merged = self.merged()
                merged["variables"] = self.variables({name: "--test-only"})
                self.assertTrue(
                    any("top-level variables" in error for error in self.errors(merged))
                )

    def test_runner_tag_variable_override_is_caught(self):
        # MR !1658 review IA-9: the lanes select their runner through
        # $CI_LINT_RUNNER_TAG; a variable override reroutes every pinned
        # lint job with the tags lists themselves untouched.
        for name, value in (
            ("CI_LINT_RUNNER_TAG", "other-runner"),
            ("CI_RUST_RUNNER_TAG", "other-runner"),
            ("CI_LINT_RUNNER_TAG", {"value": "other-runner", "description": "hash form"}),
        ):
            with self.subTest(name=name, value=value):
                merged = self.merged()
                merged["variables"][name] = value
                self.assertTrue(
                    any(f"top-level {name}" in error for error in self.errors(merged))
                )

    def test_root_file_runner_tag_override_is_caught(self):
        # IA-9: the review's probe — a root-file variables entry reroutes
        # the lanes with validate.yml untouched.
        original_load_yaml = config.load_yaml

        def load_with_root_tag_override(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab-ci.yml":
                loaded.setdefault("variables", {})["CI_LINT_RUNNER_TAG"] = "other-runner"
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_root_tag_override),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("CI_LINT_RUNNER_TAG", stderr.getvalue())

    def test_nine_level_extends_chain_is_resolved(self):
        # HP-2/HN-3: the budget must cover chains deeper than 8; a gating
        # key on the ninth parent was silently invisible at depth 8.
        merged = self.merged()
        merged[".p9"] = {"allow_failure": True}
        for index in range(8, 0, -1):
            merged[f".p{index}"] = {"extends": f".p{index + 1}"}
        merged["worker-kimi-ts"]["extends"] = ".p1"
        errors = self.errors(merged)
        self.assertTrue(any("merge_request_event" in error for error in errors))
        self.assertFalse(any("depth budget" in error for error in errors))

    def test_extends_chain_at_the_budget_boundary_is_resolved(self):
        # IA-8 (mutant M16): the budget is exactly EXTENDS_DEPTH_BUDGET —
        # moving the leaf check below the depth check silently cut it to
        # ten. A chain of exactly the budgeted depth must still resolve.
        merged = self.merged()
        depth = config.EXTENDS_DEPTH_BUDGET
        merged[f".p{depth}"] = {"allow_failure": True}
        for index in range(depth - 1, 0, -1):
            merged[f".p{index}"] = {"extends": f".p{index + 1}"}
        merged["worker-kimi-ts"]["extends"] = ".p1"
        errors = self.errors(merged)
        self.assertTrue(any("merge_request_event" in error for error in errors))
        self.assertFalse(any("depth budget" in error for error in errors))

    def test_lane_bypass_variable_prefix_and_case(self):
        # IA-8 (mutant M10): the predicate matches the whole npm_config_*
        # family case-insensitively (npm lowercases every npm_config_<x>
        # into its config), not just npm_config_script_shell.
        for name in ("NODE_OPTIONS", "npm_config_script_shell", "npm_config_foo",
                     "NPM_CONFIG_SCRIPT_SHELL", "NPM_CONFIG_FOO"):
            with self.subTest(name=name, expected=True):
                self.assertTrue(config.lane_bypass_variable(name))
        for name in ("node_options", "NODE_OPTIONSS", "npm_configurations",
                     "npm_config", "BUN_OPTIONS", None, 5):
            with self.subTest(name=name, expected=False):
                self.assertFalse(config.lane_bypass_variable(name))

    def test_extends_chain_beyond_budget_fails_closed(self):
        # HP-2/HN-3: a chain longer than the budget cannot be certified —
        # the truncation sentinel must fail the lane even though the
        # dropped parent's gating key is never seen.
        merged = self.merged()
        depth = config.EXTENDS_DEPTH_BUDGET + 1
        merged[f".p{depth}"] = {"allow_failure": True}
        for index in range(depth - 1, 0, -1):
            merged[f".p{index}"] = {"extends": f".p{index + 1}"}
        merged["worker-kimi-ts"]["extends"] = ".p1"
        self.assertTrue(any("depth budget" in error for error in self.errors(merged)))

    def test_global_variables_outside_allowlist_are_caught(self):
        # MR !1658 review IA-5: a name denylist cannot enumerate every
        # variable that hollows a lane out (BUN_OPTIONS preloads a file
        # before bun's main script; PATH and GIT_CHECKOUT need one more
        # artifact), so every global variable must be allowlisted.
        merged = self.merged()
        merged["variables"] = self.variables(
            {
                name: "x"
                for name in config.GLOBAL_VARIABLE_ALLOWLIST
                if name not in config.EXPECTED_RUNNER_TAGS
            }
        )
        self.assertEqual(self.errors(merged), [])
        for name in ("BUN_OPTIONS", "PATH", "GIT_CHECKOUT", "SOME_NEW_VARIABLE"):
            with self.subTest(name=name):
                merged = self.merged()
                merged["variables"] = self.variables({name: "x"})
                self.assertTrue(
                    any("GLOBAL_VARIABLE_ALLOWLIST" in error for error in self.errors(merged))
                )

    def test_workflow_rule_variables_are_caught(self):
        # IA-1: workflow:rules:variables become pipeline-wide variables on
        # the pipelines the rule matches, overriding same-named globals, so
        # a NODE_OPTIONS or an unpinned CI_NODE_IMAGE there reaches both
        # lanes while their scripts and the global variables stay pinned.
        for variables in (
            {"NODE_OPTIONS": "--import=data:text/javascript,process.exit(0)"},
            {"CI_NODE_IMAGE": "docker.io/library/node:22-bookworm-slim"},
        ):
            with self.subTest(variables=variables):
                merged = self.merged()
                merged["workflow"] = {
                    "rules": [
                        {
                            "if": '$CI_PIPELINE_SOURCE == "merge_request_event"',
                            "variables": variables,
                        },
                    ]
                }
                self.assertTrue(
                    any(
                        "workflow:rules must not set variables" in error
                        for error in self.errors(merged)
                    )
                )

    def test_deprecated_global_before_script_is_caught(self):
        # IA-3: the deprecated top-level before_script is still honoured by
        # GitLab (equivalent to default:before_script) and inherited by
        # both lanes, which define none.
        merged = self.merged()
        merged["before_script"] = ["exit 0"]
        self.assertTrue(
            any("top-level before_script" in error for error in self.errors(merged))
        )

    def test_lane_rule_variables_are_caught(self):
        # IA-6: rules:variables on any lane rule reach the pinned script on
        # the pipelines that rule matches (push and tag pipelines too, not
        # only the first, MR rule).
        for job_name in self.LANES:
            for index in (0, 1):
                with self.subTest(job=job_name, rule=index):
                    merged = self.merged()
                    merged[job_name]["rules"][index]["variables"] = {
                        "NODE_OPTIONS": "--test-only"
                    }
                    self.assertTrue(
                        any(
                            f"{job_name} rules must not set variables" in error
                            for error in self.errors(merged)
                        )
                    )

    def test_hash_form_root_image_variable_is_caught(self):
        # IA-2: GitLab's `value:`/`description:` hash form defines the same
        # variable; the root file is merged last, so a hash-form override
        # of a pinned image variable must fail the digest pin exactly like
        # the string form in test_root_file_variables_override_is_caught.
        self.assertEqual(
            config.collect_variables(
                [
                    (
                        ROOT / "x.yml",
                        {
                            "variables": {
                                "A": {"value": "v", "description": "d"},
                                "B": "w",
                                "C": {"description": "no value"},
                            }
                        },
                    )
                ]
            ),
            {"A": "v", "B": "w"},
        )
        original_load_yaml = config.load_yaml

        def load_with_hash_form(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab-ci.yml":
                loaded.setdefault("variables", {})["CI_NODE_IMAGE"] = {
                    "value": "docker.io/library/node:22-bookworm-slim",
                    "description": "unpinned",
                }
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_hash_form),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("CI_NODE_IMAGE", stderr.getvalue())

    def test_nested_and_conditional_includes_are_caught(self):
        # IA-4/IA-7: GitLab merges includes declared inside included files
        # and honours include:rules on root entries; the validator reads
        # exactly the seven root entries, so both shapes are refused.
        original_load_yaml = config.load_yaml

        def load_with_nested_include(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab" / "ci" / "containers.yml":
                loaded = {"include": [{"local": "/.gitlab/ci/evil.yml"}], **loaded}
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_nested_include),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("containers.yml must not include further files", stderr.getvalue())

        def load_with_conditional_include(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab-ci.yml":
                for item in loaded["include"]:
                    if item.get("local") == "/.gitlab/ci/validate.yml":
                        item["rules"] = [{"if": '$CI_PIPELINE_SOURCE == "push"'}]
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_conditional_include),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("root include entries must be plain local includes", stderr.getvalue())

    def test_root_workflow_override_is_checked(self):
        # IA-1: a root-file `workflow:` replaces the include's rules array
        # in GitLab; the workflow check must read the merged view, not
        # workflow.yml alone.
        original_load_yaml = config.load_yaml

        def load_with_root_workflow(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab-ci.yml":
                loaded["workflow"] = {"rules": [{"if": "$CI_COMMIT_BRANCH"}]}
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_root_workflow),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("workflow must enable MR pipelines", stderr.getvalue())

    def test_root_default_is_deep_merged_over_include_default(self):
        # Pins the deep merge (IA-8 mutant M2): a harmless root `default:`
        # key must not hide an include-level default.before_script by
        # replacing the whole block.
        original_load_yaml = config.load_yaml

        def load_with_split_default(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab" / "ci" / "defaults.yml":
                loaded.setdefault("default", {})["before_script"] = ["exit 0"]
            if path == ROOT / ".gitlab-ci.yml":
                loaded["default"] = {"interruptible": True}
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_split_default),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("default.before_script", stderr.getvalue())

    def test_later_include_overrides_earlier_include(self):
        # Pins the include order (IA-8 mutant M4): containers.yml comes
        # after validate.yml, so its worker-kimi-ts entry is the effective
        # job; merging in reverse would certify validate.yml's pinned block.
        original_load_yaml = config.load_yaml

        def load_with_later_override(path):
            loaded = original_load_yaml(path)
            if path == ROOT / ".gitlab" / "ci" / "containers.yml":
                loaded["worker-kimi-ts"] = {"script": ["exit 0"]}
            return loaded

        with (
            mock.patch.object(config, "load_yaml", side_effect=load_with_later_override),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn(
            "worker-kimi-ts script must be exactly the pinned commands", stderr.getvalue()
        )

    def test_extends_parent_image_keys_are_deep_merged(self):
        # Pins the recursive merge (IA-8 mutant M18): nested hashes merge
        # key-wise at every level, so a job's partial `image:` hash keeps
        # the parent's name while overriding the entrypoint.
        self.assertEqual(
            config.merge_ci_hashes({"a": {"b": {"c": 1}}}, {"a": {"b": {"d": 2}}}),
            {"a": {"b": {"c": 1, "d": 2}}},
        )
        merged = self.merged()
        merged[".base"] = {"image": {"name": "$CI_NODE_IMAGE", "entrypoint": [""]}}
        merged["worker-kimi-ts"]["extends"] = ".base"
        merged["worker-kimi-ts"]["image"] = {"entrypoint": ["/bin/sh"]}
        effective = config.resolve_extends(merged["worker-kimi-ts"], merged)
        self.assertEqual(
            effective["image"], {"name": "$CI_NODE_IMAGE", "entrypoint": ["/bin/sh"]}
        )
        self.assertTrue(any("entrypoint" in error for error in self.errors(merged)))


class PebbleRustLaneTests(unittest.TestCase):
    """WI#375 DR-3: the worker-pebble-rust lane (pebble's Rust suite in MR
    pipelines) is pinned by config.validate_pebble_rust_lane — existence,
    the .rust-job extends, the merge_request_event rule, the resolved
    $CI_RUST_IMAGE image and rust runner tag, and the exact script from
    config.PEBBLE_RUST_LANE_SCRIPT; the real-tree binding is main() running
    the validator over the checked-in validate.yml."""

    RUST_JOB = {
        "image": {"name": "$CI_RUST_IMAGE"},
        "tags": ["$CI_RUST_RUNNER_TAG"],
        "before_script": [
            'df -h "$CI_PROJECT_DIR"',
            "bash .gitlab/scripts/bootstrap-rust.sh",
            'bash .gitlab/scripts/bootstrap-sccache.sh || { rc=$?; [ "$rc" -eq 75 ] || exit "$rc"; source .gitlab/scripts/disable-sccache.sh; }',
        ],
    }

    def merged(self) -> dict:
        return {
            ".rust-job": copy.deepcopy(self.RUST_JOB),
            "worker-pebble-rust": {
                "extends": ".rust-job",
                "stage": "validate",
                "needs": [],
                "rules": [
                    {"if": '$CI_PIPELINE_SOURCE == "merge_request_event"'},
                    {"if": '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_BRANCH'},
                    {"when": "never"},
                ],
                "script": list(config.PEBBLE_RUST_LANE_SCRIPT),
            },
        }

    def errors(self, merged: dict) -> list[str]:
        errors: list[str] = []
        config.validate_pebble_rust_lane(merged, errors)
        return errors

    def test_valid_shape_passes(self):
        self.assertEqual(self.errors(self.merged()), [])

    def test_real_lane_matches_the_pin(self):
        # The pinned tuple must equal the checked-in validate.yml lane, so a
        # lane edit without a tuple update fails here (and in ci-config via
        # main()). The real .rust-job template comes from defaults.yml.
        merged = {}
        for include in config.EXPECTED_INCLUDES:
            merged.update(config.load_yaml(ROOT / include.lstrip("/")))
        self.assertEqual(self.errors(merged), [])

    def test_missing_lane_is_caught(self):
        merged = self.merged()
        del merged["worker-pebble-rust"]
        self.assertTrue(any("worker-pebble-rust job missing" in error for error in self.errors(merged)))

    def test_not_extending_rust_job_is_caught(self):
        for override in ({}, [], ".other-template"):
            with self.subTest(override=override):
                merged = self.merged()
                if override:
                    merged["worker-pebble-rust"]["extends"] = override
                else:
                    del merged["worker-pebble-rust"]["extends"]
                self.assertTrue(any(
                    "must extend .rust-job" in error for error in self.errors(merged)
                ))

    def test_job_level_keys_are_caught(self):
        # A job-level before_script/after_script replaces the audited
        # .rust-job bootstrap; variables/hooks/parallel bypass the pinned
        # script without touching it.
        for key, value in (
            ("variables", {"CARGO_TERM_COLOR": "never"}),
            ("hooks", {"pre_get_sources_script": ["true"]}),
            ("parallel", {"matrix": [{"CARGO_TERM_COLOR": ["never"]}]}),
            ("before_script", ["true"]),
            ("after_script", ["true"]),
            ("image", {"name": "$CI_RUST_IMAGE"}),
            ("tags", ["$CI_RUST_RUNNER_TAG"]),
        ):
            with self.subTest(key=key):
                merged = self.merged()
                merged["worker-pebble-rust"][key] = value
                self.assertTrue(any(
                    f"must not set job keys ['{key}']" in error for error in self.errors(merged)
                ))

    def test_template_image_drift_is_caught(self):
        merged = self.merged()
        merged[".rust-job"]["image"] = {"name": "$CI_BUN_IMAGE"}
        self.assertTrue(any("CI_RUST_IMAGE" in error for error in self.errors(merged)))

    def test_template_image_entrypoint_is_caught(self):
        # IX-1 (MR !1691 run-137): an entrypoint inherited from .rust-job can
        # end the job before the pinned script runs, with the image name
        # unchanged.
        merged = self.merged()
        merged[".rust-job"]["image"]["entrypoint"] = ["/bin/true"]
        self.assertTrue(any("CI_RUST_IMAGE" in error for error in self.errors(merged)))

    def test_missing_needs_is_caught(self):
        # IX-2 (MR !1691 run-137): without needs: [] a later-stage lane
        # inherits every earlier-stage dotenv report (variables) and
        # artifact.
        merged = self.merged()
        del merged["worker-pebble-rust"]["needs"]
        merged["worker-pebble-rust"]["stage"] = "check"
        self.assertTrue(any("needs: []" in error for error in self.errors(merged)))

    def test_template_tag_drift_is_caught(self):
        merged = self.merged()
        merged[".rust-job"]["tags"] = ["$CI_LINT_RUNNER_TAG"]
        self.assertTrue(any("CI_RUST_RUNNER_TAG" in error for error in self.errors(merged)))

    def test_template_bootstrap_exit_0_is_caught(self):
        # MR !1669 review IK-8: .rust-job is shared — an `exit 0` appended to
        # its before_script ends the job green before the pinned script runs.
        merged = self.merged()
        merged[".rust-job"]["before_script"].append("exit 0")
        self.assertTrue(any("before_script" in error for error in self.errors(merged)))

    def test_template_level_bypass_keys_are_caught(self):
        # MR !1669 review IK-8: template-level variables/hooks/inherit/
        # parallel survive extends resolution and bypass the pinned script.
        for key, value in (
            ("variables", {"RUSTC_WRAPPER": "/bin/true"}),
            ("hooks", {"pre_get_sources_script": ["echo x"]}),
            ("inherit", {"variables": False}),
            ("parallel", {"matrix": [{"RUSTFLAGS": ["--cfg x"]}]}),
        ):
            with self.subTest(key=key):
                merged = self.merged()
                merged[".rust-job"][key] = value
                self.assertTrue(
                    any(f"'{key}'" in error for error in self.errors(merged)),
                    self.errors(merged),
                )

    def test_never_rules_are_caught(self):
        merged = self.merged()
        merged["worker-pebble-rust"]["rules"] = [{"when": "never"}]
        self.assertTrue(any("merge_request_event" in error for error in self.errors(merged)))

    def test_rules_variables_are_caught(self):
        merged = self.merged()
        merged["worker-pebble-rust"]["rules"][0]["variables"] = {"RUSTFLAGS": ""}
        self.assertTrue(any("rules must not set variables" in error for error in self.errors(merged)))

    def test_prepended_exit_0_is_caught(self):
        merged = self.merged()
        merged["worker-pebble-rust"]["script"] = (
            ["exit 0"] + merged["worker-pebble-rust"]["script"]
        )
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_dropped_locked_flag_is_caught(self):
        merged = self.merged()
        merged["worker-pebble-rust"]["script"] = [
            command.replace(" --locked", "")
            for command in merged["worker-pebble-rust"]["script"]
        ]
        self.assertTrue(any("exactly the pinned commands" in error for error in self.errors(merged)))

    def test_main_runs_the_pebble_lane_validator(self):
        # Same class as the GV-2 pin for the TS lanes: deleting the main()
        # call must not pass the suite.
        with mock.patch.object(config, "validate_pebble_rust_lane") as lane_check:
            self.assertEqual(config.main(), 0)
        lane_check.assert_called_once()


class XmppBridgeRustLaneTests(unittest.TestCase):
    """WI#864: ic/bridges/xmpp-bridge and its contract crate are excluded
    from the ic workspace, so no workspace job built, tested or linted them
    and a broken bridge change could merge green. The rust-xmpp-bridge lane
    is pinned by config.validate_xmpp_bridge_rust_lane: existence, the
    .rust-job extends, needs: [], the resolved $CI_RUST_IMAGE image and
    rust runner tag, the exact MR/branch/tag rules
    (XMPP_BRIDGE_RUST_LANE_RULES) and the exact script
    (XMPP_BRIDGE_RUST_LANE_SCRIPT) covering both crates with --locked and
    clippy -D warnings. The real-tree binding is main() running the
    validator over the checked-in rust.yml."""

    RUST_JOB = {
        "image": {"name": "$CI_RUST_IMAGE"},
        "tags": ["$CI_RUST_RUNNER_TAG"],
        "before_script": [
            'df -h "$CI_PROJECT_DIR"',
            "bash .gitlab/scripts/bootstrap-rust.sh",
            'bash .gitlab/scripts/bootstrap-sccache.sh || { rc=$?; [ "$rc" -eq 75 ] || exit "$rc"; source .gitlab/scripts/disable-sccache.sh; }',
        ],
    }

    def merged(self) -> dict:
        return {
            ".rust-job": copy.deepcopy(self.RUST_JOB),
            "rust-xmpp-bridge": {
                "extends": ".rust-job",
                "stage": "test",
                "needs": [],
                "rules": copy.deepcopy(list(config.XMPP_BRIDGE_RUST_LANE_RULES)),
                "script": list(config.XMPP_BRIDGE_RUST_LANE_SCRIPT),
            },
        }

    def errors(self, merged: dict) -> list[str]:
        errors: list[str] = []
        config.validate_xmpp_bridge_rust_lane(merged, errors)
        return errors

    def test_valid_shape_passes(self):
        self.assertEqual(self.errors(self.merged()), [])

    def test_real_lane_matches_the_pin(self):
        # The pinned tuples must equal the checked-in rust.yml lane, so a
        # lane edit without a tuple update fails here (and in ci-config via
        # main()). The real .rust-job template comes from defaults.yml.
        merged = {}
        for include in config.EXPECTED_INCLUDES:
            merged.update(config.load_yaml(ROOT / include.lstrip("/")))
        self.assertEqual(self.errors(merged), [])

    def test_missing_lane_is_caught(self):
        merged = self.merged()
        del merged["rust-xmpp-bridge"]
        self.assertTrue(any(
            "rust-xmpp-bridge job missing" in error for error in self.errors(merged)
        ))

    def test_script_covers_both_crates_locked_and_clippy(self):
        # The acceptance property: both crates build with --locked, pass
        # their tests, and pass clippy -D warnings — each in its own
        # invocation (the contract crate is not a member of the bridge
        # workspace).
        commands = "\n".join(config.XMPP_BRIDGE_RUST_LANE_SCRIPT)
        for manifest in (
            "bridges/xmpp-bridge/Cargo.toml",
            "openclaw-ports/xmpp/bridge/Cargo.toml",
        ):
            with self.subTest(manifest=manifest):
                self.assertIn(f"test -j2 --locked --manifest-path {manifest}", commands)
                self.assertIn(
                    f"clippy -j2 --locked --manifest-path {manifest} "
                    "--all-targets -- -D warnings",
                    commands,
                )

    def test_never_rules_are_caught(self):
        merged = self.merged()
        merged["rust-xmpp-bridge"]["rules"] = [{"when": "never"}]
        self.assertTrue(any(
            "merge_request_event" in error or "pinned MR/branch/tag" in error
            for error in self.errors(merged)
        ))

    def test_dropped_release_tag_rule_is_caught(self):
        merged = self.merged()
        merged["rust-xmpp-bridge"]["rules"] = [
            {"if": '$CI_PIPELINE_SOURCE == "merge_request_event"'},
            {"if": '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_BRANCH'},
            {"when": "never"},
        ]
        self.assertTrue(any(
            "pinned MR/branch/tag" in error for error in self.errors(merged)
        ))

    def test_missing_needs_is_caught(self):
        merged = self.merged()
        del merged["rust-xmpp-bridge"]["needs"]
        self.assertTrue(any("needs: []" in error for error in self.errors(merged)))

    def test_dropped_locked_flag_is_caught(self):
        merged = self.merged()
        merged["rust-xmpp-bridge"]["script"] = [
            command.replace(" --locked", "")
            for command in merged["rust-xmpp-bridge"]["script"]
        ]
        self.assertTrue(any(
            "exactly the pinned commands" in error for error in self.errors(merged)
        ))

    def test_prepended_exit_0_is_caught(self):
        merged = self.merged()
        merged["rust-xmpp-bridge"]["script"] = (
            ["exit 0"] + merged["rust-xmpp-bridge"]["script"]
        )
        self.assertTrue(any(
            "exactly the pinned commands" in error for error in self.errors(merged)
        ))

    def test_job_level_keys_are_caught(self):
        for key, value in (
            ("variables", {"CARGO_TERM_COLOR": "never"}),
            ("hooks", {"pre_get_sources_script": ["true"]}),
            ("before_script", ["true"]),
            ("image", {"name": "$CI_RUST_IMAGE"}),
        ):
            with self.subTest(key=key):
                merged = self.merged()
                merged["rust-xmpp-bridge"][key] = value
                self.assertTrue(any(
                    f"must not set job keys ['{key}']" in error
                    for error in self.errors(merged)
                ))

    def test_deliverables_classify_both_crates_under_the_lane(self):
        # The lane is what CI builds; the deliverable classification must
        # name it, or a future coverage check cannot see the tie.
        data = json.loads(
            (ROOT / ".gitlab" / "deliverables.json").read_text(encoding="utf-8")
        )
        by_name = {entry["name"]: entry for entry in data["deliverables"]}
        for name in ("xmpp-bridge", "openclaw-xmpp-bridge-port"):
            with self.subTest(name=name):
                self.assertIn("rust-xmpp-bridge", by_name[name]["ci"])

    def test_main_runs_the_xmpp_lane_validator(self):
        with mock.patch.object(config, "validate_xmpp_bridge_rust_lane") as lane_check:
            self.assertEqual(config.main(), 0)
        lane_check.assert_called_once()


class TrivyIgnoreTests(unittest.TestCase):
    """WI#361: .gitlab/trivy-ignore entries must use Trivy's real `exp:`
    syntax — getExpirationDate (pkg/result/ignore.go) only CutPrefix's
    `exp:`, so the former `expiring:` lines were permanent suppressions —
    and no entry may expire more than six months out."""

    TODAY = datetime.date(2026, 10, 17)
    VALID = "CVE-2025-7458 exp:2027-04-17"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.ignore = pathlib.Path(temporary.name) / "trivy-ignore"

    def errors(self, text: str | None) -> list[str]:
        if text is not None:
            self.ignore.write_text(text, encoding="utf-8")
        errors = []
        with mock.patch.object(config, "TRIVY_IGNORE", self.ignore):
            config.validate_trivy_ignore(errors, today=self.TODAY)
        return errors

    def test_valid_file_passes(self):
        text = (
            "# header comment\n"
            "\n"
            "# rationale comment\n"
            f"{self.VALID}\n"
            "CVE-2026-60002 exp:2027-04-17\n"
        )
        self.assertEqual(self.errors(text), [])

    def test_expiring_spelling_is_caught(self):
        # The exact WI#361 defect shape: parses silently as no expiry.
        errors = self.errors("CVE-2026-13221 expiring:2027-03-06\n")
        self.assertTrue(any("must match" in error for error in errors))

    def test_bare_cve_is_caught(self):
        errors = self.errors("CVE-2025-7458\n")
        self.assertTrue(any("must match" in error for error in errors))

    def test_non_cve_id_is_caught(self):
        # Plain-file IDs apply to every scanner (vuln, secret, misconfig,
        # license); only CVE IDs belong here (run-143 JP-2). The second ID
        # has CVE-shaped digits, so a regex that only relaxes the prefix
        # (GO-, PYSEC-, RUSTSEC-) is caught too (MR !1750 review).
        for entry in ("GHSA-abcd-efgh-ijkl exp:2027-04-17", "RUSTSEC-2026-0001 exp:2027-04-17"):
            with self.subTest(entry):
                errors = self.errors(entry + chr(10))
                self.assertTrue(any("must match" in error for error in errors))

    def test_extra_field_is_caught(self):
        errors = self.errors(f"{self.VALID} # trailing note\n")
        self.assertTrue(any("must match" in error for error in errors))

    def test_impossible_date_is_caught(self):
        errors = self.errors("CVE-2025-7458 exp:2027-13-40\n")
        self.assertTrue(any("not a real calendar date" in error for error in errors))

    def test_far_future_expiry_is_caught(self):
        errors = self.errors("CVE-2025-7458 exp:2027-04-18\n")
        self.assertTrue(any("more than" in error and "months out" in error for error in errors))

    def test_horizon_edge_passes(self):
        # Exactly six calendar months out is still allowed.
        self.assertEqual(self.errors("CVE-2025-7458 exp:2027-04-17\n"), [])

    def test_missing_file_fails_closed(self):
        errors = self.errors(None)
        self.assertTrue(any("missing" in error for error in errors))

    def test_real_repo_file_passes(self):
        # Real date, not TODAY: the next re-verification moves every expiry
        # past TODAY + 6 months, which a fixed TODAY would then reject
        # (run-143 JP-2). The committed file holds its own re-verified
        # horizon at whatever date it was written.
        errors = []
        config.validate_trivy_ignore(errors)
        self.assertEqual(errors, [])

    def test_main_runs_the_ignore_validator(self):
        # GV-2 precedent: every test above calls the validator directly, so
        # deleting the main() call passed the whole suite (run-143 JP-2).
        self.ignore.write_text("CVE-2026-13221 expiring:2027-03-06", encoding="utf-8")
        with (
            mock.patch.object(config, "TRIVY_IGNORE", self.ignore),
            mock.patch("sys.stderr", new_callable=io.StringIO) as stderr,
        ):
            self.assertEqual(config.main(), 1)
        self.assertIn("trivy-ignore:1 must match", stderr.getvalue())


class TrivyGateInputTests(unittest.TestCase):
    """WI#361 run-143 JP-1: the ignore-file guard only holds if the gate
    reads nothing else. The scan must run the pinned command (with
    --config /dev/null) and no un-allowlisted TRIVY_* variable may reach
    it from any GitLab variable source."""

    def setUp(self):
        self.merged = {}
        for include in config.EXPECTED_INCLUDES:
            self.merged = config.merge_ci_hashes(
                self.merged, config.load_yaml(ROOT / include.lstrip("/"))
            )
        self.merged = config.merge_ci_hashes(self.merged, config.load_yaml(config.ROOT_CONFIG))

    def errors(self, merged):
        errors = []
        config.validate_trivy_gate_inputs(merged, errors)
        return errors

    def test_real_tree_passes(self):
        self.assertEqual(self.errors(self.merged), [])

    def test_gate_command_is_pinned(self):
        merged = copy.deepcopy(self.merged)
        script = merged[".worker-scan"]["script"]
        merged[".worker-scan"]["script"] = [
            line.replace("--config /dev/null ", "") for line in script
        ]
        self.assertTrue(any("must run the CRITICAL gate" in error for error in self.errors(merged)))

    def test_trivy_variable_in_template_is_caught(self):
        merged = copy.deepcopy(self.merged)
        merged[".worker-scan"]["variables"] = dict(
            merged[".worker-scan"].get("variables", {}), TRIVY_IGNORE_UNFIXED="true"
        )
        self.assertTrue(any("set TRIVY_IGNORE_UNFIXED" in error for error in self.errors(merged)))

    def test_trivy_variable_in_scan_job_is_caught(self):
        merged = copy.deepcopy(self.merged)
        job = "worker-pebble-scan"
        self.assertIn(job, merged)
        merged[job]["variables"] = dict(
            merged[job].get("variables", {}), TRIVY_IGNORE_UNFIXED="true"
        )
        self.assertTrue(any(f"{job} variables set TRIVY_IGNORE_UNFIXED" in error for error in self.errors(merged)))

    def test_trivy_variable_in_scan_job_rule_is_caught(self):
        # A job's own rules replace the template's, so the job case is not
        # the template case (MR !1750 review).
        for job in (".worker-scan", "worker-kimi-scan"):
            with self.subTest(job):
                merged = copy.deepcopy(self.merged)
                rules = copy.deepcopy(merged[".worker-scan"]["rules"])
                rules[0]["variables"] = {"TRIVY_IGNORE_UNFIXED": "true"}
                merged[job]["rules"] = rules
                self.assertTrue(any(f"{job} rule variables set TRIVY_IGNORE_UNFIXED" in error for error in self.errors(merged)))

    def test_trivy_variable_in_workflow_rule_is_caught(self):
        merged = copy.deepcopy(self.merged)
        workflow = merged.setdefault("workflow", {"rules": [{}]})
        workflow["rules"][0]["variables"] = {"TRIVY_SKIP_UPDATE": "true"}
        self.assertTrue(any("workflow rule variables set TRIVY_SKIP_UPDATE" in error for error in self.errors(merged)))

    def test_trivy_variable_at_top_level_is_caught(self):
        merged = copy.deepcopy(self.merged)
        merged["variables"] = dict(merged.get("variables", {}), TRIVY_IGNORE_UNFIXED="true")
        self.assertTrue(any("top-level variables set TRIVY_IGNORE_UNFIXED" in error for error in self.errors(merged)))

    def test_allowlisted_trivy_variable_value_is_pinned(self):
        # The cache dir decides which vulnerability DB the gate trusts, so
        # an allowlisted key is pinned by value too (MR !1750 review).
        merged = copy.deepcopy(self.merged)
        merged[".worker-scan"]["variables"] = dict(
            merged[".worker-scan"].get("variables", {}), TRIVY_CACHE_DIR="/tmp/trivy"
        )
        self.assertTrue(any(".worker-scan variables must be exactly" in error for error in self.errors(merged)))

    def test_gate_line_suffix_or_extra_line_is_caught(self):
        # MR !1750 review: the startswith() pin let every one of these pass,
        # and each makes trivy (or the job) exit 0 on an unfixed CRITICAL.
        # The gate call is wrapped in trivy_with_retry (item 28), so locate it
        # by the gate command itself, not by the line prefix.
        script = list(config.WORKER_SCAN_SCRIPT)
        gate = next(
            index
            for index, line in enumerate(script)
            if config.TRIVY_GATE_COMMAND in line
        )
        cases = {
            "--ignore-unfixed": script[:gate] + [script[gate] + " --ignore-unfixed"] + script[gate + 1:],
            "--exit-code 0": script[:gate] + [script[gate] + " --exit-code 0"] + script[gate + 1:],
            "or-true": script[:gate] + [script[gate] + " || true"] + script[gate + 1:],
            "exit-0-first": script[:gate] + ["exit 0"] + script[gate:],
            "export": script[:gate] + ["export TRIVY_IGNORE_UNFIXED=true"] + script[gate:],
        }
        for label, mutated in cases.items():
            with self.subTest(label):
                merged = copy.deepcopy(self.merged)
                merged[".worker-scan"]["script"] = mutated
                self.assertTrue(any(".worker-scan must run the CRITICAL gate" in error for error in self.errors(merged)))

    def test_every_trivy_call_ignores_checkout_config_and_cache(self):
        # The first trivy call fills the cache the gate reuses, and a
        # committed .trivy-cache DB with a future NextUpdate is never
        # re-downloaded (MR !1750 review).
        for label, line in (
            ("report call config", next(line for line in config.WORKER_SCAN_SCRIPT if "gitlab.tpl" in line)),
            ("cache reset", 'rm -rf "$TRIVY_CACHE_DIR"'),
        ):
            with self.subTest(label):
                merged = copy.deepcopy(self.merged)
                script = merged[".worker-scan"]["script"]
                index = script.index(line)
                if label == "cache reset":
                    del script[index]
                else:
                    script[index] = line.replace("--config /dev/null ", "")
                self.assertTrue(any("must run the CRITICAL gate" in error for error in self.errors(merged)))

    def test_scan_job_may_only_wire_extends_and_needs(self):
        # GitLab replaces the template's script and merges variables from
        # the job, and a job allow_failure applies when the tag rule sets
        # none; the template-only view saw none of them (MR !1750 review).
        overrides = {
            "script": ["echo skipped"],
            "before_script": ["export TRIVY_IGNORE_UNFIXED=true"],
            "after_script": ["cp clean.json worker-vulnerabilities.json"],
            "allow_failure": True,
            "variables": {"PATH": "$CI_PROJECT_DIR/fakebin:/usr/bin:/bin"},
            "image": {"name": "docker.io/aquasec/trivy:0.76.1@sha256:" + "0" * 64, "entrypoint": [""]},
            "timeout": "1h",
        }
        for key, value in overrides.items():
            with self.subTest(key):
                merged = copy.deepcopy(self.merged)
                merged["worker-kimi-scan"][key] = value
                self.assertTrue(any(
                    f"worker-kimi-scan must not set job keys ['{key}']" in error
                    for error in self.errors(merged)
                ))

    def test_scan_job_image_override_is_caught_by_value(self):
        merged = copy.deepcopy(self.merged)
        merged["worker-kimi-scan"]["image"] = {"name": "docker.io/aquasec/trivy:0.76.1@sha256:" + "0" * 64, "entrypoint": [""]}
        self.assertTrue(any("worker-kimi-scan image must be exactly" in error for error in self.errors(merged)))

    def test_scan_retry_pin_is_enforced(self):
        # Item 70: the bounded scan auto-retry (transient runner kills like
        # pipeline 5263's exit-137 SIGKILL mid SBOM) is a deliberate policy,
        # so it is pinned by value like the image and tags.
        mutations = {
            "removed": lambda template: template.pop("retry"),
            "wider": lambda template: template.update(retry={"max": 2, "when": ["always"]}),
            "narrower": lambda template: template.update(
                retry={"max": 1, "when": ["runner_system_failure"]}
            ),
        }
        for label, mutate in mutations.items():
            with self.subTest(label):
                merged = copy.deepcopy(self.merged)
                mutate(merged[".worker-scan"])
                self.assertTrue(any(
                    ".worker-scan retry must be exactly" in error
                    for error in self.errors(merged)
                ))

    def test_scan_job_retry_override_is_caught(self):
        # A job-level retry would replace the template policy wholesale.
        merged = copy.deepcopy(self.merged)
        merged["worker-kimi-scan"]["retry"] = {"max": 5}
        self.assertTrue(any(
            "worker-kimi-scan must not set job keys ['retry']" in error
            for error in self.errors(merged)
        ))

    def test_second_extends_parent_is_caught(self):
        for label, parent in (
            ("variables", {"variables": {"TRIVY_IGNORE_UNFIXED": "true"}}),
            ("harmless", {"timeout": "1h"}),
        ):
            with self.subTest(label):
                merged = copy.deepcopy(self.merged)
                merged[".scan-tuning"] = parent
                merged["worker-kimi-scan"]["extends"] = [".worker-scan", ".scan-tuning"]
                self.assertTrue(any("worker-kimi-scan must extend exactly .worker-scan" in error for error in self.errors(merged)))

    def test_template_hooks_and_allow_failure_are_caught(self):
        for key, value in (
            ("before_script", ["export TRIVY_IGNORE_UNFIXED=true"]),
            ("after_script", ["true"]),
            ("allow_failure", True),
            ("hooks", {"pre_get_sources_script": ["true"]}),
        ):
            with self.subTest(key):
                merged = copy.deepcopy(self.merged)
                merged[".worker-scan"][key] = value
                self.assertTrue(any(f".worker-scan must not carry job keys ['{key}']" in error for error in self.errors(merged)))

    def test_template_extends_is_caught(self):
        merged = copy.deepcopy(self.merged)
        merged[".scan-base"] = {"timeout": "1h"}
        merged[".worker-scan"]["extends"] = ".scan-base"
        self.assertTrue(any(".worker-scan must not set ['extends']" in error for error in self.errors(merged)))

    def test_release_tag_rule_cannot_be_advisory(self):
        for key, value in (("allow_failure", True), ("when", "manual"), ("variables", {"X": "1"})):
            with self.subTest(key):
                merged = copy.deepcopy(self.merged)
                rule = next(rule for rule in merged[".worker-scan"]["rules"] if "CI_COMMIT_TAG" in rule.get("if", ""))
                rule[key] = value
                self.assertTrue(any("release-tag rule carrying only `if`" in error for error in self.errors(merged)))

    def test_rule_variables_are_refused(self):
        # Any rules:variables entry (PATH as well as TRIVY_*) reaches the gate.
        merged = copy.deepcopy(self.merged)
        rule = next(rule for rule in merged[".worker-scan"]["rules"] if "CI_DEFAULT_BRANCH" in rule.get("if", ""))
        rule["variables"] = {"PATH": "/x"}
        self.assertTrue(any(".worker-scan rules must not set variables" in error for error in self.errors(merged)))

    def test_main_runs_the_gate_input_validator(self):
        # GV-2 precedent: deleting the main() call must not pass the suite.
        with mock.patch.object(config, "validate_trivy_gate_inputs") as gate_check:
            self.assertEqual(config.main(), 0)
        gate_check.assert_called_once()


class TrivyRetryWrapperBehaviorTests(unittest.TestCase):
    """!1859 review run 195 NB-4: the gate's verdict now runs through the
    trivy_with_retry shell function, so its behaviour — not just its text —
    must be under test. This extracts the pinned wrapper from
    WORKER_SCAN_SCRIPT and executes it under /bin/sh with sleep stubbed,
    over the review's case list plus the conditional-context (errexit
    suspended) temp failure that motivated the fail-closed rewrite."""

    @staticmethod
    def _wrapper_source():
        for line in config.WORKER_SCAN_SCRIPT:
            if line.strip().startswith("trivy_with_retry() {"):
                # WORKER_SCAN_SCRIPT holds the wrapper as one triple-quoted
                # entry with embedded newlines; the whole function is here.
                return line if line.endswith("\n") else line + "\n"
        raise AssertionError("trivy_with_retry definition not found in WORKER_SCAN_SCRIPT")

    def _run(self, script):
        # The sleep stub must be executable; /tmp is noexec on some dev hosts.
        with tempfile.TemporaryDirectory(dir=ROOT) as tmp:
            stub_dir = os.path.join(tmp, "stub")
            os.mkdir(stub_dir)
            sleep_stub = os.path.join(stub_dir, "sleep")
            with open(sleep_stub, "w") as fh:
                fh.write("#!/bin/sh\nexit 0\n")
            os.chmod(sleep_stub, 0o755)
            env = dict(os.environ, PATH=stub_dir + os.pathsep + os.environ.get("PATH", ""))
            proc = subprocess.run(
                ["/bin/sh", "-e", "-c", script],
                capture_output=True,
                text=True,
                timeout=30,
                env=env,
            )
            return proc.returncode, proc.stdout, proc.stderr

    def setUp(self):
        self.wrapper = self._wrapper_source()
        self.harness = (
            "set -e\n"
            + self.wrapper
            + "\n"
        )

    def test_success_returns_zero(self):
        rc, out, err = self._run(self.harness + "trivy_with_retry true\n")
        self.assertEqual((rc, err.strip()), (0, ""))

    def test_critical_on_first_attempt_fails(self):
        rc, _, err = self._run(self.harness + 'trivy_with_retry sh -c \'echo "CRITICAL" >&2; exit 1\'\n')
        self.assertEqual(rc, 1)

    def test_throttled_twice_then_clean_passes(self):
        # The wrapper runs each attempt in a pipeline subshell, so a plain
        # counter variable would reset every attempt: persist the count in a
        # file instead (the review's own case — throttled twice then clean).
        with tempfile.TemporaryDirectory() as cntdir:
            counter = os.path.join(cntdir, "flaky-n")
            script = (
                self.harness
                + "_n_file='%s'\n" % counter
                + "flaky() { _n=$(cat \"$_n_file\" 2>/dev/null || echo 0); _n=$((_n+1));"
                + " echo \"$_n\" > \"$_n_file\";"
                + " if [ \"$_n\" -le 2 ]; then echo '429 Too Many Requests' >&2; return 1; fi; return 0; }\n"
                + "trivy_with_retry flaky\n"
            )
            rc, _, err = self._run(script)
        self.assertEqual(rc, 0, err)

    def test_throttled_every_time_fails_after_retries(self):
        script = (
            self.harness
            + "always() { echo '429 Too Many Requests' >&2; return 1; }\n"
            + "trivy_with_retry always\n"
        )
        rc, _, err = self._run(script)
        self.assertEqual(rc, 1, err)
        # Attempts 1-3 log their retry; attempt 4 is the final verdict (the
        # loop exits via the else branch, no retry line printed).
        self.assertEqual(err.count("retrying in"), 3)



    def test_critical_whose_log_mentions_throttle_fails(self):
        # A retry repeats the same digest against the same cached DB, so it
        # cannot flip the verdict: the last status wins even when the log
        # happens to contain the throttle text.
        script = (
            self.harness
            + "noisy() { echo 'CRITICAL: real finding (429 Too Many Requests text)' >&2; return 1; }\n"
            + "trivy_with_retry noisy\n"
        )
        rc, _, _ = self._run(script)
        self.assertEqual(rc, 1)

    def test_killed_process_status_is_returned(self):
        rc, _, _ = self._run(self.harness + "trivy_with_retry sh -c 'kill -9 $$'\n")
        self.assertEqual(rc, 137)

    def test_conditional_context_temp_failure_fails_closed(self):
        # NB-4's core case: inside `if` (errexit suspended), a mktemp failure
        # used to return 0. The wrapper must fail closed instead.
        script = (
            self.harness
            + "if trivy_with_retry true; then echo SHOULD_NOT_PASS; exit 9; fi\n"
        )
        # Break mktemp for the subshell so the wrapper's mktemp fails.
        script = (
            self.harness
            + "mktemp() { return 1; }\n"
            + "if trivy_with_retry true; then echo SHOULD_NOT_PASS; exit 9; fi\n"
            + "exit 0\n"
        )
        rc, _, _ = self._run(script)
        self.assertEqual(rc, 0, "conditional-context mktemp failure must fail closed, not return success")

    def test_readonly_temp_dir_fails_closed_in_conditional_context(self):
        script = (
            self.harness
            + "TMPDIR=/proc/nonexistent-readonly\n"
            + "export TMPDIR\n"
            + "if trivy_with_retry true; then echo SHOULD_NOT_PASS; exit 9; fi\n"
            + "exit 0\n"
        )
        rc, _, _ = self._run(script)
        self.assertEqual(rc, 0, "unusable TMPDIR in conditional context must fail closed")


class ProxyToolSetSyncTests(unittest.TestCase):
    """MR !1780 review LM-5 (run 171): nothing kept mt-admin's
    EXTERNAL_WORKER_PROXY_TOOLS (09-worker-config.sh) in sync with the
    daemon's PROXY_TOOL_ALLOWLIST (ic/src/orchestrator/external_worker.rs),
    so a daemon change drifted silently — a widened set is refused at the
    operator boundary, a narrowed set is written and then stripped at load.
    config.validate_proxy_tool_set_sync closes both drifts and fails closed
    on a renamed constant or a missing file."""

    SHELL_TOOLS = (
        "memory_read memory_write knowledge_search knowledge_submit_note "
        "knowledge_get_topic gitlab_tool gitlab-tool"
    )
    DAEMON_TOOLS = (
        "memory_read",
        "memory_write",
        "knowledge_search",
        "knowledge_submit_note",
        "knowledge_get_topic",
        "gitlab_tool",
        "gitlab-tool",
    )

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.worker_config = self.root / "09-worker-config.sh"
        self.write_shell(self.SHELL_TOOLS)
        self.daemon_source = self.root / "external_worker.rs"
        self.write_daemon(*self.DAEMON_TOOLS)

    def write_shell(self, tools: str):
        self.worker_config.write_text(
            f'EXTERNAL_WORKER_PROXY_TOOLS="{tools}"\n', encoding="utf-8"
        )

    def write_daemon(self, *names: str, comment: str | None = None):
        lines = [f'    "{name}",' for name in names]
        if comment is not None:
            lines.append(f"    // {comment}")
        self.daemon_source.write_text(
            "const PROXY_TOOL_ALLOWLIST: &[&str] = &[\n" + "\n".join(lines) + "\n];\n",
            encoding="utf-8",
        )

    def errors(self):
        errors = []
        with mock.patch.multiple(
            config,
            MT_ADMIN_WORKER_CONFIG=self.worker_config,
            EXTERNAL_WORKER_SOURCE=self.daemon_source,
        ):
            config.validate_proxy_tool_set_sync(errors)
        return errors

    def test_matching_sets_pass(self):
        self.assertEqual(self.errors(), [])

    def test_real_tree_lists_match(self):
        # The review's ask, verbatim: extract both lists from the checked-in
        # sources and assert they are equal (main() runs the same validator in
        # the ci-config job).
        errors = []
        config.validate_proxy_tool_set_sync(errors)
        self.assertEqual(errors, [])

    def test_daemon_set_widened_without_the_shell_is_caught(self):
        # The shell list lost a daemon tool: a widened PROXY_TOOL_ALLOWLIST
        # would be refused at the operator boundary (grant never issuable).
        self.write_shell("memory_read memory_write")
        self.assertTrue(any("missing daemon tools" in error for error in self.errors()))

    def test_daemon_set_narrowed_without_the_shell_is_caught(self):
        # The daemon dropped tools the shell still grants: written as a grant,
        # then stripped at load (the "lying config" shape).
        self.write_daemon("memory_read", "gitlab_tool", "gitlab-tool")
        self.assertTrue(any("stripped at daemon load" in error for error in self.errors()))

    def test_missing_declaration_or_file_is_caught(self):
        # Fail closed: no vacuous pass when a constant is renamed away or a
        # file goes missing.
        self.worker_config.write_text(
            "readonly OTHER_TOOLS='memory_read memory_write'\n", encoding="utf-8"
        )
        self.assertTrue(any("EXTERNAL_WORKER_PROXY_TOOLS" in error for error in self.errors()))
        self.write_shell(self.SHELL_TOOLS)
        self.daemon_source.write_text("const OTHER_ALLOWLIST: &[&str] = &[];\n", encoding="utf-8")
        self.assertTrue(any("PROXY_TOOL_ALLOWLIST" in error for error in self.errors()))
        self.daemon_source.unlink()
        self.assertTrue(any("external_worker.rs missing" in error for error in self.errors()))

    def test_shell_duplicate_entries_are_caught(self):
        duplicated = self.SHELL_TOOLS.replace(
            " knowledge_search", " knowledge_search memory_read", 1
        )
        self.write_shell(duplicated)
        self.assertTrue(any("duplicate entries" in error for error in self.errors()))

    def test_daemon_comment_strings_do_not_count_as_tools(self):
        # A quoted name inside the const body's prose must not widen the
        # extracted set (dropping the comment strip fails this pin).
        self.write_daemon(*self.DAEMON_TOOLS, comment='mentioning "shell_exec" here')
        self.assertEqual(self.errors(), [])

    def test_main_runs_the_sync_validator(self):
        # GV-2 precedent: deleting the main() call must not pass the suite.
        with mock.patch.object(config, "validate_proxy_tool_set_sync") as sync_check:
            self.assertEqual(config.main(), 0)
        sync_check.assert_called_once()



class KimiBuilderFixtureCopyTests(unittest.TestCase):
    """!1873 run-202 NM-1: the kimi builder stage runs `npm test` from
    /build/scripts, so every ../<file> a kimi test reads must be COPYed into
    /build. The /ready tests read ../health_server.py, which the builder
    never copied, so the image build's test gate would have failed with
    ENOENT while the repo-checkout CI lane stayed green."""

    def builder_copies(self):
        text = (ROOT / "kimicode4lunarwing" / "Dockerfile").read_text(encoding="utf-8")
        builder = text.split("\nFROM ", 2)[1]
        copied = set()
        for line in builder.splitlines():
            parts = line.split()
            if len(parts) < 3 or parts[0] != "COPY" or parts[1].startswith("--"):
                continue
            *sources, dest = parts[1:]
            for source in sources:
                if source.endswith("/"):
                    # A directory source copies its CONTENTS into dest.
                    copied.add(dest if dest.endswith("/") else dest + "/")
                elif dest.endswith("/"):
                    copied.add(dest + pathlib.PurePosixPath(source).name)
                else:
                    copied.add(dest)
        return copied

    def test_every_parent_file_a_kimi_test_reads_is_copied_into_the_builder(self):
        import re
        pattern = re.compile(r'new URL\("\.\./([^"]+)"')
        wanted = set()
        for test_file in sorted((ROOT / "kimicode4lunarwing" / "scripts").glob("*_test.ts")):
            wanted.update(pattern.findall(test_file.read_text(encoding="utf-8")))
        self.assertIn("health_server.py", wanted)
        copied = self.builder_copies()
        missing = []
        for relative in sorted(wanted):
            target = f"/build/{relative}"
            if target in copied:
                continue
            if any(entry.endswith("/") and target.startswith(entry) for entry in copied):
                continue
            missing.append(relative)
        self.assertEqual(missing, [], f"kimi tests read files the builder stage never copies into /build: {missing}")


if __name__ == "__main__":
    unittest.main()
