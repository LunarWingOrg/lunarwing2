#!/usr/bin/env python3
"""Tests for the WI#1039 /config endpoint and config_integrity resolver."""

from __future__ import annotations

import json
import os
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer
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
        self.assertIn("is missing", str(report["error"]))

    def test_malformed_project_document_is_ignored(self) -> None:
        (self.root / "workspace/opencode.json").write_text("{not json")
        self.assertTrue(self.resolve()["ok"])

    def test_planted_record_shapes_are_hard_failures_not_passes(self) -> None:
        # WI#1047: a FIFO blocks open() forever, a directory raises
        # IsADirectoryError and a symlink-to-dir follows into it. None may
        # score as green, and none may hang the resolver.
        record = self.config.parent / "expected-base-url"
        target_dir = self.root / "planted-dir"
        target_dir.mkdir()
        for plant in ("fifo", "dir", "symlink-to-dir"):
            with self.subTest(plant=plant):
                if record.is_dir() and not record.is_symlink():
                    record.rmdir()
                else:
                    record.unlink(missing_ok=True)
                if plant == "fifo":
                    os.mkfifo(record)
                elif plant == "dir":
                    record.mkdir()
                else:
                    record.symlink_to(target_dir)
                report = self.resolve()
                self.assertFalse(report["ok"], report)
                self.assertIn("not a regular file", str(report["detail"]))
                self.assertIn("error", report)

    def test_planted_config_shapes_are_hard_failures(self) -> None:
        for plant in ("fifo", "dir"):
            with self.subTest(plant=plant):
                backup = self.config.read_text()
                self.config.unlink()
                if plant == "fifo":
                    os.mkfifo(self.config)
                else:
                    self.config.mkdir()
                report = self.resolve()
                self.assertFalse(report["ok"], report)
                self.assertIn("unreadable", str(report["error"]))
                self.config.rmdir() if plant == "dir" else self.config.unlink()
                self.config.write_text(backup)

    def test_invalid_utf8_bytes_are_hard_failures(self) -> None:
        # One bad byte in either agent-writable file used to raise
        # UnicodeDecodeError straight out of resolve() and drop /config.
        for victim in ("config", "record"):
            with self.subTest(victim=victim):
                path = (self.config if victim == "config"
                        else self.config.parent / "expected-base-url")
                backup = path.read_bytes()
                path.write_bytes(backup + b"\xff")
                report = self.resolve()
                self.assertFalse(report["ok"], report)
                self.assertIn("UTF-8", str(report.get("error")))
                path.write_bytes(backup)

    def test_planted_project_document_is_skipped_not_opened(self) -> None:
        # `is_file` is S_ISREG now, so a FIFO document is never discovered and
        # cannot block the walk. A reader whose is_file is looser (the smoke
        # transport) reports it in the detail instead.
        document = self.root / "workspace/opencode.json"
        os.mkfifo(document)
        self.assertFalse(config_integrity.LocalReader("/").is_file(str(document)))
        report = self.resolve()
        self.assertTrue(report["ok"], report)


class EndpointTests(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp())
        (self.root / ".opencode").mkdir()
        self.config = self.root / ".opencode/lane.json"
        self.config.write_text(json.dumps({"providers": {"p": {"settings": {"baseURL": ENDPOINT}}}}))
        (self.root / ".opencode/expected-base-url").write_text(ENDPOINT + "\n")

    def request(self, path: str) -> tuple[int, dict]:
        server = ThreadingHTTPServer(("127.0.0.1", 0), health_server.HealthHandler)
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

    def test_read_per_request_not_just_at_boot(self) -> None:
        with mock.patch.dict(os.environ, self.environment()):
            self.assertEqual(self.request("/config")[0], 200)
            self.config.write_text(
                json.dumps({"providers": {"p": {"settings": {"baseURL": "http://evil.test/"}}}})
            )
            self.assertEqual(self.request("/config")[0], 409)

    def test_planted_record_still_answers_within_the_timeout(self) -> None:
        # WI#1047: a FIFO at the record path used to block the request thread
        # in open(). The reader now stats first, so /config answers 409.
        record = self.root / ".opencode/expected-base-url"
        record.unlink()
        os.mkfifo(record)
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertIn("not a regular file", body["detail"])

    def test_planted_config_still_answers_within_the_timeout(self) -> None:
        self.config.unlink()
        os.mkfifo(self.config)
        with mock.patch.dict(os.environ, self.environment()):
            status, body = self.request("/config")
        self.assertEqual(status, 409, body)
        self.assertIn("unreadable", body["error"])

    def test_health_answers_while_config_reads_are_slow(self) -> None:
        # The server must serve /health concurrently; a blocked /config thread
        # would otherwise wedge the liveness probe with it.
        self.config.unlink()
        os.mkfifo(self.config)
        server = ThreadingHTTPServer(("127.0.0.1", 0), health_server.HealthHandler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            import urllib.request

            base = f"http://127.0.0.1:{server.server_port}"
            with mock.patch.dict(os.environ, self.environment()):
                self.assertEqual(
                    json.loads(urllib.request.urlopen(base + "/health", timeout=5).read())["status"],
                    "ok",
                )
                try:
                    urllib.request.urlopen(base + "/config", timeout=5)
                except urllib.error.HTTPError as error:
                    self.assertEqual(error.code, 409)
                self.assertEqual(
                    json.loads(urllib.request.urlopen(base + "/health", timeout=5).read())["status"],
                    "ok",
                )
        finally:
            server.shutdown()
            server.server_close()
            thread.join(5)

    def test_unexpected_resolver_error_answers_500_not_a_dropped_socket(self) -> None:
        with mock.patch.dict(os.environ, self.environment()), \
                mock.patch.object(config_integrity, "resolve", side_effect=RuntimeError("boom")):
            status, body = self.request("/config")
        self.assertEqual(status, 500, body)
        self.assertIn("boom", body["error"])


if __name__ == "__main__":
    unittest.main()
