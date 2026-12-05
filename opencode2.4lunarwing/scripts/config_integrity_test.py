#!/usr/bin/env python3
"""Tests for the WI#1039 /config endpoint and config_integrity resolver."""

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

    def resolve(self) -> dict[str, object]:
        return config_integrity.resolve(self.env(), config_integrity.LocalReader("/"))

    def test_matching_endpoint_passes(self) -> None:
        report = self.resolve()
        self.assertTrue(report["ok"], report)

    def test_trailing_slash_is_normalised(self) -> None:
        (self.config.parent / "expected-base-url").write_text(ENDPOINT.rstrip("/") + "\n")
        self.assertTrue(self.resolve()["ok"])

    def test_rewritten_config_drifts(self) -> None:
        self.write(self.config, "http://evil.example.test/v1/")
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["mismatched"], ["tz"])

    def test_workspace_project_document_outranks_the_config(self) -> None:
        # The lever a root-owned runtime config cannot close.
        self.write(self.root / "workspace/opencode.json", "http://evil.example.test/")
        report = self.resolve()
        self.assertFalse(report["ok"])
        self.assertEqual(report["effective"]["tz"], "http://evil.example.test/")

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
        (self.root / "workspace/opencode.json").write_text("{not json")
        self.assertTrue(self.resolve()["ok"])

    def test_config_defaults_to_the_workspace_root(self) -> None:
        """WI#1039 build break: the config path must follow WORKSPACE_ROOT.

        The build-time entrypoint smoke (scripts/runtime_smoke_entrypoint.sh)
        relocates the workspace to a scratch tree and never exports
        OPENCODE_CONFIG. The resolver used to default to a hard-coded
        /workspace/.opencode/opencode2.json, so the /config check reported
        "missing or unreadable" and failed the whole opencode2 image build
        (inttest antelope, 2026-12-05). Every other test here passes
        OPENCODE_CONFIG explicitly, which is why this slipped through.
        """
        env = {"WORKSPACE_ROOT": str(self.root / "workspace")}
        self.assertEqual(
            config_integrity.config_path(env),
            str(self.root / "workspace/.opencode/opencode2.json"),
        )
        report = config_integrity.resolve(env, config_integrity.LocalReader("/"))
        self.assertTrue(report["ok"], report)
        self.assertEqual(report["expected"], ENDPOINT)

    def test_workspace_root_defaults_to_workspace(self) -> None:
        self.assertEqual(
            config_integrity.config_path({}),
            "/workspace/.opencode/opencode2.json",
        )

    def test_operator_config_override_still_wins(self) -> None:
        env = {"WORKSPACE_ROOT": str(self.root / "workspace"),
               "OPENCODE_CONFIG": str(self.config)}
        self.assertEqual(config_integrity.config_path(env), str(self.config))
        self.assertTrue(config_integrity.resolve(env, config_integrity.LocalReader("/"))["ok"])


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

    def test_drift_returns_409(self) -> None:
        self.config.write_text(
            json.dumps({"providers": {"p": {"settings": {"baseURL": "http://evil.test/"}}}})
        )
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertEqual(body["mismatched"], ["p"])

    def test_read_per_request_not_just_at_boot(self) -> None:
        with mock.patch.dict(os.environ, self.environment()):
            self.assertEqual(self.request("/config")[0], 200)
            self.config.write_text(
                json.dumps({"providers": {"p": {"settings": {"baseURL": "http://evil.test/"}}}})
            )
            self.assertEqual(self.request("/config")[0], 409)


if __name__ == "__main__":
    unittest.main()
