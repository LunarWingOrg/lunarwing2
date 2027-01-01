#!/usr/bin/env python3

import contextlib
import importlib.util
import os
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import junit_report as junit


ROOT = pathlib.Path(__file__).resolve().parents[2]
REPORT_PATH = ROOT / "junit-python.xml"
COMPUTER_USE_SUITES = [
    "test_cu_server",
    "test_cu_control",
    "test_cu_xkb",
    "test_cu_wayland_wire",
    "test_cu_wlr",
    "test_cu_env",
    "test_cu_portal",
    "test_cu_selection",
    "test_cu_vision",
    "test_cu_cli",
]
ROOT_SUITES = [
    "lunarwing_mt_onboard.tests",
    "lunarwing_mt_onboard.export_tests",
    "lunarwing_mt_onboard.verify_tests",
    "lunarwing_mt_onboard.secrets_tests",
    "lunarwing_mt_onboard.upgrade_tests",
    "lunarwing_mt_onboard.upgrade_runtime_tests",
    "lunarwing_mt_onboard_web.web_tests",
    "hermes_kawarimi.model_tests",
    "hermes_kawarimi.extract_tests",
    "hermes_kawarimi.mapper_tests",
    "hermes_kawarimi.tool_transcript_tests",
    "hermes_kawarimi.skills_extract_tests",
    "hermes_kawarimi.skills_mapper_tests",
    "hermes_kawarimi.config_tests",
    "hermes_kawarimi.loader_tests",
    "hermes_kawarimi.loader_populate_tests",
    "hermes_kawarimi.loader_skills_tests",
    "hermes_kawarimi.skills_install_tests",
    "hermes_kawarimi.memory_providers_tests",
    "hermes_kawarimi.kanban_tests",
    "hermes_kawarimi.embeddings_tests",
    "hermes_kawarimi.workspace_files_tests",
    "hermes_kawarimi.mem0_api_tests",
    "hermes_kawarimi.wizard_tests",
    "hermes_kawarimi.leftovers_tests",
    "hermes_kawarimi.libsql_path_tests",
    "hermes_kawarimi.libsql_store_tests",
    "hermes_kawarimi.cli_tests",
]


@contextlib.contextmanager
def import_from(path: pathlib.Path):
    previous_cwd = pathlib.Path.cwd()
    sys.path.insert(0, str(path))
    os.chdir(path)
    try:
        yield
    finally:
        os.chdir(previous_cwd)
        sys.path.remove(str(path))


def run_suite(label: str, modules: list[str], records: list[dict]) -> tuple[bool, int, int]:
    suite = unittest.defaultTestLoader.loadTestsFromNames(modules)
    return run_loaded_suite(label, suite, records)


def run_loaded_suite(label: str, suite, records: list[dict]) -> tuple[bool, int, int]:
    count = suite.countTestCases()
    if count == 0:
        print(f"ERROR: {label} loaded zero tests", file=sys.stderr)
        return False, 0, 0

    print(f"\n=== {label}: {count} tests ===")
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    records.extend(
        junit.suite_records(
            label,
            result.failures + result.errors,
            result.skipped,
            count,
        )
    )
    return result.wasSuccessful(), count, len(result.skipped)


def load_file_suite(path: pathlib.Path):
    """Load a .gitlab/tests module by path; its hidden parent is not importable."""
    spec = importlib.util.spec_from_file_location(path.stem, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return unittest.defaultTestLoader.loadTestsFromModule(module)


def main() -> int:
    sys.path.insert(0, str(ROOT))
    records: list[dict] = []
    ok, total, skipped = run_suite("onboarding, web, and Kawarimi", ROOT_SUITES, records)

    adapter = ROOT / "darkirc_channel_for_lunarwing" / "darkirc" / "adapter"
    with import_from(adapter):
        adapter_ok, adapter_total, adapter_skipped = run_suite(
            "DarkIRC adapter",
            ["test_split", "test_adapter_integration", "test_outbox"],
            records,
        )

    # Stdlib-only connector suite: fakes stand in for the compositor, D-Bus
    # and grim, so it needs neither PyGObject nor a display.
    computer = ROOT / "projects" / "computer-use"
    with import_from(computer), import_from(computer / "tests"):
        computer_ok, computer_total, computer_skipped = run_suite(
            "Wayland computer-use connector",
            COMPUTER_USE_SUITES,
            records,
        )

    # These suites also run in ci-config's unittest discovery. Register them
    # here so the Git-enabled python-unit lane exercises their end-to-end cases.
    guard_ok, guard_total, guard_skipped = run_loaded_suite(
        "deny.toml advisory guards",
        load_file_suite(ROOT / ".gitlab" / "tests" / "test_deny_toml_guards.py"),
        records,
    )
    vendor_ok, vendor_total, vendor_skipped = run_loaded_suite(
        "vendored git-source guards",
        load_file_suite(ROOT / ".gitlab" / "tests" / "test_vendor_git_sources.py"),
        records,
    )
    scan_ok, scan_total, scan_skipped = run_loaded_suite(
        "two-pass secret scanning",
        load_file_suite(ROOT / ".gitlab" / "tests" / "test_scan_secrets.py"),
        records,
    )
    edge_ok, edge_total, edge_skipped = run_loaded_suite(
        "edge read-timeout probe",
        load_file_suite(ROOT / ".gitlab" / "tests" / "test_edge_read_timeout_probe.py"),
        records,
    )
    bounded_ok, bounded_total, bounded_skipped = run_loaded_suite(
        "bounded-turn probe",
        load_file_suite(ROOT / ".gitlab" / "tests" / "test_bounded_turn_probe.py"),
        records,
    )

    # WI#1071: the /config resolver and its health endpoint were only ever
    # copied into the worker image, never executed here. They are stdlib-only
    # and create their own temp workspaces, so run them in the ordinary lane.
    # The runtime smoke is included too, otherwise its order-sensitive
    # transport-level cases only gate a manual protected build (AVA-1).
    lane = ROOT / "opencode2.4lunarwing"
    with import_from(lane / "scripts"):
        config_ok, config_total, config_skipped = run_suite(
            "opencode2 config integrity",
            ["config_integrity_test", "runtime_smoke_test"],
            records,
        )

    junit.write(REPORT_PATH, records)
    total += (
        adapter_total
        + computer_total
        + guard_total
        + vendor_total
        + scan_total
        + edge_total
        + bounded_total
        + config_total
    )
    skipped += (
        adapter_skipped
        + computer_skipped
        + guard_skipped
        + vendor_skipped
        + scan_skipped
        + edge_skipped
        + bounded_skipped
        + config_skipped
    )
    if skipped:
        print(f"ERROR: {skipped} Python test(s) skipped; CI prerequisites are incomplete", file=sys.stderr)
        return 1
    if (
        not ok
        or not adapter_ok
        or not computer_ok
        or not guard_ok
        or not vendor_ok
        or not scan_ok
        or not edge_ok
        or not bounded_ok
        or not config_ok
    ):
        return 1

    print(f"Python test suites passed: {total} tests, no skips.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
