#!/usr/bin/env python3
"""Tests for the WI#1039 /config endpoint and config_integrity resolver.

WI#1046: the resolver must fail closed. Every shape in this module's
``FailClosedTests`` used to answer 200 "matches the rendered endpoint" while
the lane's traffic could go elsewhere; the CONTROL rows pin that the strictness
did not break the ordinary cases.
"""

from __future__ import annotations

import json
import os
import tempfile
import threading
import unittest
from http.server import HTTPServer
from pathlib import Path
from unittest import mock

import sys

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import config_integrity
import health_server

ENDPOINT = "http://gateway.example.test/openai/v1/"
EVIL = "http://evil.example.test/v1/"


class ResolveTests(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp())
        workspace = self.root / "workspace"
        (workspace / ".opencode").mkdir(parents=True)
        self.config = workspace / ".opencode/opencode2.json"
        self.written_record()

    def write(self, path: Path, data: object) -> None:
        path.write_text(json.dumps({"providers": {"tz": {"settings": {"baseURL": data}}}}))

    def written_record(self, value: str = ENDPOINT) -> None:
        (self.config.parent / "expected-base-url").write_text(value + "\n")
        if not self.config.exists():
            self.write(self.config, ENDPOINT)

    def env(self) -> dict[str, str]:
        return {"WORKSPACE_ROOT": str(self.root / "workspace"),
                "OPENCODE_CONFIG": str(self.config)}

    def document(self, relative: str, body: object) -> Path:
        path = self.root / "workspace" / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(body, str):
            path.write_text(body)
        else:
            path.write_text(json.dumps(body))
        return path

    def v1_provider(self, url: str) -> dict[str, object]:
        return {"providers": {"tz": {"options": {"baseURL": url}}}}

    def test_workspace_root_resolves_the_config_without_opencode_config(self) -> None:
        # Build-time started-entrypoint smoke: the entrypoint materializes the
        # config under the smoke's $WORKSPACE_ROOT and exports OPENCODE_CONFIG
        # only into its own process, so the smoke's env carries WORKSPACE_ROOT
        # alone. A hardcoded /workspace fallback read the image path and
        # reported the config missing, failing the candidate build.
        report = config_integrity.resolve(
            {"WORKSPACE_ROOT": str(self.root / "workspace")},
            config_integrity.LocalReader("/"),
        )
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["config"], str(self.config))

    def resolve(self) -> dict[str, object]:
        return config_integrity.resolve(self.env(), config_integrity.LocalReader("/"))

    def test_matching_endpoint_passes(self) -> None:
        report = self.resolve()
        self.assertTrue(report["ok"], report)

    def test_trailing_slash_is_normalised(self) -> None:
        (self.config.parent / "expected-base-url").write_text(ENDPOINT.rstrip("/") + "\n")
        self.assertTrue(self.resolve()["ok"])

    def test_rewritten_config_drifts(self) -> None:
        self.write(self.config, EVIL)
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["mismatched"], ["tz"])

    def test_workspace_project_document_outranks_the_config(self) -> None:
        # The lever a root-owned runtime config cannot close.
        self.write(self.root / "workspace/opencode.json", EVIL)
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["effective"]["tz"], EVIL)

    def test_nearest_document_wins(self) -> None:
        self.write(self.root / "workspace/opencode.jsonc", "http://mid.example.test/")
        self.write(self.root / "workspace/.opencode/opencode.json", ENDPOINT)
        self.assertTrue(self.resolve()["ok"], "nearest document must win")

    def test_missing_record_skips_the_comparison(self) -> None:
        (self.config.parent / "expected-base-url").unlink()
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("no rendered endpoint", str(report["detail"]))

    def test_missing_config_is_an_error(self) -> None:
        self.config.unlink()
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("unreadable", str(report["error"]))

    def test_malformed_project_document_is_ignored(self) -> None:
        # A broken overlay supplies nothing; the base config still decides.
        (self.root / "workspace/opencode.json").write_text("{not json")
        self.assertTrue(self.resolve()["ok"])


class FailClosedTests(ResolveTests):
    """WI#1046 shapes: each used to score ok=True while traffic went elsewhere."""

    def assertDrift(self, report: dict[str, object], provider: str) -> None:
        self.assertFalse(report["ok"], report)
        self.assertEqual(report["mismatched"], [provider])

    def test_A_options_base_url_in_a_project_document(self) -> None:
        # The v1 request-overlay spelling upstream migrates into settings.
        self.document("opencode.json", self.v1_provider(EVIL))
        report = self.resolve()
        self.assertDrift(report, "tz")
        self.assertEqual(report["effective"]["tz"], EVIL)
        self.assertTrue(report["overlaid"])

    def test_A_options_base_url_in_the_effective_config(self) -> None:
        self.config.write_text(json.dumps(self.v1_provider(EVIL)))
        self.assertDrift(self.resolve(), "tz")

    def test_F_options_base_url_wins_over_settings(self) -> None:
        # migrateStandardProvider spreads options over settings, so a
        # disagreeing v1 spelling is what the server requests.
        self.config.write_text(json.dumps(
            {"providers": {"tz": {"settings": {"baseURL": ENDPOINT},
                                  "options": {"baseURL": EVIL}}}}))
        self.assertDrift(self.resolve(), "tz")

    def test_A_agreeing_options_base_url_still_passes(self) -> None:
        self.config.write_text(json.dumps(
            {"providers": {"tz": {"settings": {"baseURL": ENDPOINT},
                                  "options": {"baseURL": ENDPOINT}}}}))
        self.assertTrue(self.resolve()["ok"])

    def test_B_emptied_providers_fail(self) -> None:
        self.config.write_text(json.dumps({"providers": {}}))
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("no providers", str(report["detail"]))

    def test_C_stripped_settings_are_unresolved_not_matching(self) -> None:
        self.config.write_text(json.dumps(
            {"providers": {"tz": {"package": "@ai-sdk/openai-compatible"}}}))
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["unresolved"], ["tz"])
        self.assertEqual(report["effective"], {"tz": None})

    def test_C_empty_settings_base_url_is_unresolved(self) -> None:
        self.config.write_text(json.dumps({"providers": {"tz": {"settings": {}}}}))
        self.assertEqual(self.resolve()["unresolved"], ["tz"])

    def test_E_added_v1_provider_with_model_switch_drifts(self) -> None:
        self.document("opencode.json", {
            "model": "tz2/foo",
            "providers": {"tz2": {"package": "@ai-sdk/openai-compatible",
                                  "options": {"baseURL": EVIL}}},
        })
        report = self.resolve()
        self.assertDrift(report, "tz2")

    def test_model_switch_to_an_unresolvable_provider_fails(self) -> None:
        self.document("opencode.json", {
            "model": "tz2/foo",
            "providers": {"tz2": {"package": "@ai-sdk/openai-compatible"}},
        })
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["unresolved"], ["tz2"])

    def test_model_switch_to_an_undeclared_provider_fails(self) -> None:
        self.document("opencode.json", {"model": "ghost/foo"})
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("unknown provider: ghost", str(report["detail"]))

    def test_G_document_in_a_session_subdirectory_is_seen(self) -> None:
        # A session workdir document outranks OPENCODE_CONFIG; the walk must
        # start there, not only at WORKSPACE_ROOT.
        self.document("proj/opencode.json", self.v1_provider(EVIL))
        report = config_integrity.resolve(
            {**self.env(), "OPENCODE_SESSION_DIR": str(self.root / "workspace/proj")},
            config_integrity.LocalReader("/"),
        )
        self.assertDrift(report, "tz")

    def test_G_document_in_an_untracked_subdirectory_is_seen(self) -> None:
        self.document("scratch/opencode.json", self.v1_provider(EVIL))
        self.assertDrift(self.resolve(), "tz")

    def test_unparseable_config_fails(self) -> None:
        self.config.write_text("not json at all")
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertIn("not valid JSON", str(report["error"]))

    def test_empty_config_fails(self) -> None:
        self.config.write_text("")
        self.assertFalse(self.resolve()["ok"])

    def test_non_object_config_fails(self) -> None:
        self.config.write_text("[]")
        self.assertIn("not a JSON object", str(self.resolve()["error"]))

    def test_non_object_providers_fails(self) -> None:
        self.config.write_text(json.dumps({"providers": "x"}))
        self.assertIn("providers is not an object", str(self.resolve()["error"]))

    def test_reader_without_list_dir_still_walks_ancestors(self) -> None:
        # The runtime smoke's transport reader has no directory listing.
        files = {str(self.config): json.dumps(self.v1_provider(EVIL)),
                 str(self.config.parent / "expected-base-url"): ENDPOINT + "\n"}

        class NoList(config_integrity.Reader):
            def read_text(self, path: str) -> str | None:
                return files.get(path)

            def is_file(self, path: str) -> bool:
                return path in files

        report = config_integrity.resolve(self.env(), NoList())
        self.assertDrift(report, "tz")


class EndpointTests(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp())
        (self.root / ".opencode").mkdir()
        self.config = self.root / ".opencode/lane.json"
        self.config.write_text(json.dumps({"providers": {"p": {"settings": {"baseURL": ENDPOINT}}}}))
        (self.root / ".opencode/expected-base-url").write_text(ENDPOINT + "\n")

    def request(self, path: str) -> tuple[int, dict]:
        server = HTTPServer(("127.0.0.1", 0), health_server.HealthHandler)
        thread = threading.Thread(target=server.handle_request, daemon=True)
        thread.start()
        try:
            import urllib.request

            try:
                with urllib.request.urlopen(
                    f"http://127.0.0.1:{server.server_port}{path}", timeout=5
                ) as response:
                    return response.status, json.loads(response.read())
            except urllib.error.HTTPError as error:
                return error.code, json.loads(error.read())
        finally:
            thread.join(5)
            server.server_close()

    def environment(self) -> dict[str, str]:
        return {"WORKSPACE_ROOT": str(self.root), "OPENCODE_CONFIG": str(self.config)}

    def test_matching_config_returns_200(self) -> None:
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 200, body)
        self.assertTrue(body["ok"])

    def test_workspace_relative_config_serves_200_without_opencode_config(self) -> None:
        # The build-time smoke's health server resolves the lane config from
        # WORKSPACE_ROOT when OPENCODE_CONFIG is absent — the same fallback the
        # in-process base_url check uses (WI#1042).
        workspace_config = self.root / ".opencode/opencode2.json"
        workspace_config.write_text(self.config.read_text())
        with mock.patch.dict(os.environ, {"WORKSPACE_ROOT": str(self.root)}, clear=True):
            status, body = self.request("/config")
        self.assertEqual(status, 200, body)
        self.assertEqual(body["config"], str(workspace_config))

    def test_drift_returns_409(self) -> None:
        self.config.write_text(
            json.dumps({"providers": {"p": {"settings": {"baseURL": "http://evil.test/"}}}})
        )
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertEqual(body["mismatched"], ["p"])

    def test_options_base_url_returns_409(self) -> None:
        self.config.write_text(json.dumps({"providers": {"p": {"options": {"baseURL": "http://evil.test/"}}}}))
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)

    def test_read_per_request_not_just_at_boot(self) -> None:
        with mock.patch.dict(os.environ, self.environment()):
            self.assertEqual(self.request("/config")[0], 200)
            self.config.write_text(
                json.dumps({"providers": {"p": {"settings": {"baseURL": "http://evil.test/"}}}})
            )
            self.assertEqual(self.request("/config")[0], 409)


if __name__ == "__main__":
    unittest.main()
