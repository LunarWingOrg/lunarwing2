"""Tests for the Mem0 API reader.

The endpoint is operator-supplied and the credential is the source agent's
own, so the properties that matter are: an untrusted home can never redirect
the request, the key never reaches a warning or an error, and a store that
cannot be read is reported rather than treated as empty.
"""

from __future__ import annotations

import json
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import ClassVar
from unittest import mock

from hermes_kawarimi import mem0_api


class _Handler(BaseHTTPRequestHandler):
    pages: ClassVar[dict] = {}
    status: int = 200
    seen: ClassVar[dict] = {}
    calls: ClassVar[list] = []

    def do_POST(self) -> None:
        self.do_GET()

    def do_GET(self) -> None:
        from urllib.parse import parse_qs, urlparse

        parsed = urlparse(self.path)
        query = parse_qs(parsed.query)
        _Handler.seen = {
            "path": parsed.path,
            "query": query,
            "auth": self.headers.get("Authorization"),
            "api_key": self.headers.get("X-API-Key"),
            "method": self.command,
            "body": json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"null"),
        }
        _Handler.calls.append(_Handler.seen)
        page = int(query.get("page", ["1"])[0])
        raw = json.dumps(_Handler.pages.get(page, {"results": []})).encode()
        self.send_response(_Handler.status)
        if _Handler.status == 302:
            self.send_header("Location", "/redirected")
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *args: object) -> None:
        return


class _Server:
    def __init__(self, test: unittest.TestCase, pages: dict, status: int = 200) -> None:
        _Handler.pages = pages
        _Handler.calls = []
        _Handler.status = status
        self.server = HTTPServer(("127.0.0.1", 0), _Handler)
        threading.Thread(target=self.server.serve_forever, args=(0.01,), daemon=True).start()
        test.addCleanup(self.server.server_close)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"

    def stop(self) -> None:
        self.server.shutdown()


def _home(test: unittest.TestCase, **files: str) -> Path:
    root = Path(test.enterContext(tempfile.TemporaryDirectory()))
    for name, content in files.items():
        (root / name).write_text(content, encoding="utf-8")
    return root


class ConfigTest(unittest.TestCase):
    def test_platform_defaults(self) -> None:
        home = _home(self, **{"mem0.json": json.dumps({"api_key": "k", "user_id": "u1"})})
        config = mem0_api.config_from_home(home, "https://api.mem0.ai")
        self.assertEqual(config.url, "https://api.mem0.ai/v3/memories/")
        self.assertEqual(config.user_id, "u1")

    def test_self_hosted_path(self) -> None:
        config = mem0_api.Mem0ApiConfig(base_url="https://mem0.internal", api_key="k")
        self.assertEqual(config.url, "https://mem0.internal/memories")

    def test_key_falls_back_to_the_env_file(self) -> None:
        home = _home(self, **{".env": '# comment\nMEM0_API_KEY="from-env"\nOTHER=1\n'})
        config = mem0_api.config_from_home(home, "https://api.mem0.ai")
        self.assertEqual(config.api_key, "from-env")

    def test_no_credential_is_none(self) -> None:
        self.assertIsNone(mem0_api.config_from_home(_home(self), "https://api.mem0.ai"))

    def test_the_home_never_chooses_the_host(self) -> None:
        """A MEM0_HOST in the untrusted home must not become the endpoint."""
        home = _home(
            self,
            **{
                "mem0.json": json.dumps({"api_key": "k", "host": "http://evil.example"}),
                ".env": "MEM0_HOST=http://evil.example\n",
            }
        )
        config = mem0_api.config_from_home(home, "https://api.mem0.ai")
        self.assertTrue(config.url.startswith("https://api.mem0.ai"))
        self.assertNotIn("evil.example", config.url)


class ValidateTest(unittest.TestCase):
    def test_https_is_allowed(self) -> None:
        self.assertIsNone(mem0_api.validate(mem0_api.Mem0ApiConfig(base_url="https://x", api_key="k", user_id="u")))

    def test_loopback_http_is_allowed(self) -> None:
        for base in ("http://localhost:8000", "http://127.0.0.1:8000"):
            self.assertIsNone(
                mem0_api.validate(mem0_api.Mem0ApiConfig(base_url=base, api_key="k", agent_id="a")), base
            )

    def test_remote_plaintext_http_is_refused(self) -> None:
        refusal = mem0_api.validate(
            mem0_api.Mem0ApiConfig(base_url="http://mem0.internal", api_key="k")
        )
        self.assertIn("plaintext HTTP", refusal or "")

    def test_a_non_http_scheme_is_refused(self) -> None:
        refusal = mem0_api.validate(
            mem0_api.Mem0ApiConfig(base_url="file:///etc/passwd", api_key="k")
        )
        self.assertIn("not http(s)", refusal or "")


class ReadTest(unittest.TestCase):
    def test_unscoped_read_refused_before_http(self) -> None:
        with mock.patch.object(mem0_api, "_request") as request:
            for base in ("https://api.mem0.ai", "https://oss.example"):
                config = mem0_api.Mem0ApiConfig(base_url=base, api_key="key", user_id=" ")
                store = mem0_api.read_mem0_api(config)
                self.assertIn("user_id", store.warnings[0])
            request.assert_not_called()

    def test_reads_facts_and_paginates(self) -> None:
        first_page = [
            {
                "id": "m1",
                "memory": "likes tea",
                "categories": ["pref"],
                "metadata": {"channel": "cli"},
                "created_at": "2024-01-01",
            },
            {"id": "m2", "memory": "works on LunarWing", "user_id": "u1"},
        ]
        pages = {
            1: {"results": first_page, "count": 3, "next": "https://other.example/"},
            2: {"results": [{"id": "m3", "memory": "third"}], "count": 3, "next": None},
        }
        server = _Server(self, pages)
        config = mem0_api.Mem0ApiConfig(
            base_url=server.base, api_key="sk-secret", user_id="u1", agent_id="hermes"
        )
        try:
            with mock.patch.object(mem0_api, "PLATFORM_BASE_URL", server.base):
                store = mem0_api.read_mem0_api(config)
        finally:
            server.stop()

        self.assertEqual(store.count, 3)
        self.assertFalse(store.warnings)
        self.assertEqual(store.facts[0].source_id, "m1")
        self.assertEqual(store.facts[0].content, "likes tea")
        self.assertEqual(store.facts[0].category, "pref")
        self.assertEqual(store.facts[0].tags, ["pref"])
        self.assertEqual(store.facts[0].attributes["metadata.channel"], "cli")
        self.assertEqual(store.facts[1].attributes["user_id"], "u1")
        self.assertEqual(_Handler.seen["auth"], "Token sk-secret")
        self.assertIsNone(_Handler.seen["api_key"])
        self.assertEqual(_Handler.seen["method"], "POST")
        self.assertEqual(_Handler.seen["path"], "/v3/memories/")
        self.assertEqual(_Handler.seen["body"], {"filters": {"user_id": "u1", "agent_id": "hermes"}})
        self.assertEqual(_Handler.seen["query"], {"page": ["2"], "page_size": ["100"]})

    def test_a_bare_list_response_is_accepted(self) -> None:
        server = _Server(self, {1: [{"id": "m1", "memory": "one"}]})
        try:
            store = mem0_api.read_mem0_api(
                mem0_api.Mem0ApiConfig(base_url=server.base, api_key="k", user_id="u")
            )
        finally:
            server.stop()
        self.assertEqual(store.count, 1)

    def test_a_memories_envelope_is_accepted(self) -> None:
        server = _Server(self, {1: {"memories": [{"id": "m1", "memory": "one"}]}})
        try:
            store = mem0_api.read_mem0_api(
                mem0_api.Mem0ApiConfig(base_url=server.base, api_key="k", user_id="u")
            )
        finally:
            server.stop()
        self.assertEqual(store.count, 1)

    def test_rows_without_text_are_skipped(self) -> None:
        server = _Server(self, {1: {"results": [{"id": "m1"}, {"id": "m2", "memory": "  "}]}})
        try:
            store = mem0_api.read_mem0_api(
                mem0_api.Mem0ApiConfig(base_url=server.base, api_key="k", user_id="u")
            )
        finally:
            server.stop()
        self.assertEqual(store.count, 0)
        self.assertIn("malformed", store.warnings[0])

    def test_no_credential_is_a_warning_not_a_crash(self) -> None:
        store = mem0_api.read_mem0_api(mem0_api.Mem0ApiConfig(base_url="https://x"))
        self.assertEqual(store.count, 0)
        self.assertTrue(any("MEM0_API_KEY" in w for w in store.warnings))

    def test_a_refused_endpoint_is_a_warning_not_a_request(self) -> None:
        store = mem0_api.read_mem0_api(
            mem0_api.Mem0ApiConfig(base_url="http://mem0.internal", api_key="sk-secret")
        )
        self.assertEqual(store.count, 0)
        self.assertTrue(any("plaintext HTTP" in w for w in store.warnings))
        self.assertNotIn("sk-secret", " ".join(store.warnings))

    def test_an_unreachable_endpoint_raises_without_the_key(self) -> None:
        with self.assertRaises(mem0_api.Mem0ApiError) as ctx:
            mem0_api.read_mem0_api(
                mem0_api.Mem0ApiConfig(base_url="http://127.0.0.1:9", api_key="sk-secret", user_id="u")
            )
        self.assertNotIn("sk-secret", str(ctx.exception))

    def test_a_non_json_response_raises(self) -> None:
        class _NotJson(_Handler):
            def do_GET(self) -> None:
                raw = b"<html>nope</html>"
                self.send_response(200)
                self.send_header("Content-Type", "text/html")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        server = HTTPServer(("127.0.0.1", 0), _NotJson)
        self.addCleanup(server.server_close)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        base = f"http://127.0.0.1:{server.server_address[1]}"
        try:
            with self.assertRaises(mem0_api.Mem0ApiError):
                mem0_api.read_mem0_api(mem0_api.Mem0ApiConfig(base_url=base, api_key="k", run_id="r"))
        finally:
            server.shutdown()

    def test_oss_uses_scoped_top_k_and_reports_unverified_default_twenty(self) -> None:
        rows = [{"id": f"m{i}", "memory": f"fact {i}"} for i in range(20)]
        server = _Server(self, {1: {"results": rows}})
        try:
            store = mem0_api.read_mem0_api(
                mem0_api.Mem0ApiConfig(base_url=server.base, api_key="k", agent_id="a")
            )
        finally:
            server.stop()
        self.assertEqual(len(_Handler.calls), 1)
        self.assertEqual(_Handler.seen["method"], "GET")
        self.assertEqual(_Handler.seen["query"], {"agent_id": ["a"], "top_k": ["1000"]})
        self.assertEqual(_Handler.seen["api_key"], "k")
        self.assertIsNone(_Handler.seen["auth"])
        self.assertEqual(store.count, 20)
        self.assertIn("incomplete", store.warnings[0])

    def test_oss_needs_a_valid_total_and_no_continuation_to_claim_completeness(self) -> None:
        config = mem0_api.Mem0ApiConfig("https://oss.example", "key", user_id="u")
        for pagination in ({"count": True}, {"count": 2}, {"count": 1, "next": "more"}):
            response = {"results": [{"id": "m1", "memory": "one"}], **pagination}
            with self.subTest(pagination=pagination), mock.patch.object(
                mem0_api, "_request", return_value=response
            ):
                store = mem0_api.read_mem0_api(config)
                self.assertEqual(store.count, 1)
                self.assertIn("incomplete", " ".join(store.warnings))

    def test_redirect_is_not_followed(self) -> None:
        server = _Server(self, {}, status=302)
        self.addCleanup(server.stop)
        with self.assertRaises(mem0_api.Mem0ApiError):
            mem0_api.read_mem0_api(mem0_api.Mem0ApiConfig(server.base, "key", user_id="u"))
        self.assertEqual(len(_Handler.calls), 1)

    def test_platform_stops_on_repeated_ids_and_bounds_requests_and_rows(self) -> None:
        config = mem0_api.Mem0ApiConfig(api_key="k", user_id="u")
        rows = [{"id": f"m{i}", "memory": str(i)} for i in range(100)]
        page = {"results": rows, "count": 400, "next": "more"}
        for cap, pages, expected, calls in [(250, 4, 100, 2), (37, 4, 37, 1), (250, 1, 100, 1)]:
            with (
                self.subTest(cap=cap, pages=pages),
                mock.patch.object(mem0_api, "MAX_PROVIDER_FACTS", cap),
                mock.patch.object(mem0_api, "MAX_PAGES", pages),
                mock.patch.object(mem0_api, "_request", return_value=page) as request,
            ):
                store = mem0_api.read_mem0_api(config)
                self.assertEqual(store.count, expected)
                self.assertEqual(request.call_count, calls)
                self.assertIn("incomplete", " ".join(store.warnings))

    def test_platform_cap_applies_inside_the_last_page(self) -> None:
        pages = [
            {"count": 300, "next": "more",
             "results": [{"id": str(i), "memory": "fact"} for i in range(start, start + 100)]}
            for start in (0, 100, 200)
        ]
        with (
            mock.patch.object(mem0_api, "MAX_PROVIDER_FACTS", 250),
            mock.patch.object(mem0_api, "_request", side_effect=pages),
        ):
            store = mem0_api.read_mem0_api(mem0_api.Mem0ApiConfig(api_key="k", user_id="u"))
        self.assertEqual(store.count, 250)
        self.assertIn("fact cap", " ".join(store.warnings))

    def test_oversize_response_reports_incomplete(self) -> None:
        server = _Server(self, {1: {"results": [{"id": "m", "memory": "large"}]}})
        self.addCleanup(server.stop)
        with (
            mock.patch("hermes_kawarimi.provider_http.MAX_RESPONSE_BYTES", 10),
            self.assertRaisesRegex(mem0_api.Mem0ApiError, "byte limit"),
        ):
            mem0_api.read_mem0_api(mem0_api.Mem0ApiConfig(server.base, "k", user_id="u"))


class ExtractWiringTest(unittest.TestCase):
    def test_a_successful_read_replaces_the_disk_warning(self) -> None:
        from hermes_kawarimi.extract import extract

        home = _home(
            self,
            **{
                "mem0.json": json.dumps({"mode": "platform", "api_key": "k", "user_id": "u"}),
                "config.yaml": "memory:\n  provider: mem0\n",
            }
        )
        server = _Server(self, {1: {"results": [{"id": "m1", "memory": "one"}], "count": 1}})
        try:
            snap = extract(str(home), mem0_api_base=server.base)
        finally:
            server.stop()

        mem0 = [store for store in snap.memory_providers if store.provider == "mem0"]
        self.assertEqual(len(mem0), 1)
        self.assertEqual(mem0[0].count, 1)
        self.assertEqual(mem0[0].warnings, [])

    def test_failed_malformed_or_empty_reads_preserve_local_facts(self) -> None:
        from hermes_kawarimi.extract import extract
        from hermes_kawarimi.memory_providers import ProviderFact, ProviderStore

        home = _home(self, **{"mem0.json": json.dumps({"api_key": "k", "user_id": "u"})})
        fact = ProviderFact(provider="mem0", source_id="local", content="kept")
        local = ProviderStore(provider="mem0", source_path="disk", facts=[fact])
        for response in ({"unexpected": []}, {"results": [None]}, [], mem0_api.Mem0ApiError("failed")):
            with (
                self.subTest(response=response),
                mock.patch("hermes_kawarimi.extract.read_providers", return_value=[local]),
                mock.patch.object(mem0_api, "_request", side_effect=[response]),
            ):
                snap = extract(str(home), mem0_api_base="https://oss.example")
                self.assertEqual(snap.memory_providers[0].facts, [fact])
                self.assertTrue(snap.warnings)

    def test_a_refused_read_keeps_the_disk_warning(self) -> None:
        from hermes_kawarimi.extract import extract

        home = _home(
            self,
            **{
                "mem0.json": json.dumps({"mode": "platform", "api_key": "k"}),
                "config.yaml": "memory:\n  provider: mem0\n",
            }
        )
        snap = extract(str(home), mem0_api_base="http://evil.example")
        mem0 = [store for store in snap.memory_providers if store.provider == "mem0"]
        self.assertEqual(mem0[0].count, 0)
        self.assertTrue(any("behind an API" in w for w in mem0[0].warnings))
        self.assertTrue(any("plaintext HTTP" in w for w in snap.warnings))

    def test_no_flag_means_no_api_read(self) -> None:
        from hermes_kawarimi.extract import extract

        home = _home(
            self,
            **{
                "mem0.json": json.dumps({"mode": "platform", "api_key": "k"}),
                "config.yaml": "memory:\n  provider: mem0\n",
            }
        )
        snap = extract(str(home))
        mem0 = [store for store in snap.memory_providers if store.provider == "mem0"]
        self.assertEqual(mem0[0].count, 0)
        self.assertTrue(any("behind an API" in w for w in mem0[0].warnings))

    def test_requesting_an_api_read_without_a_credential_warns(self) -> None:
        from hermes_kawarimi.extract import extract

        home = _home(self, **{"mem0.json": json.dumps({"mode": "platform"})})
        snap = extract(str(home), mem0_api_base="https://api.mem0.ai")
        self.assertTrue(any("no MEM0_API_KEY" in w for w in snap.warnings))


if __name__ == "__main__":
    unittest.main()
