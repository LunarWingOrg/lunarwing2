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

from hermes_kawarimi import mem0_api


class _Handler(BaseHTTPRequestHandler):
    pages: dict = {}
    status: int = 200
    seen: dict = {}

    def do_GET(self) -> None:  # noqa: N802 - http.server API
        from urllib.parse import parse_qs, urlparse

        parsed = urlparse(self.path)
        query = parse_qs(parsed.query)
        _Handler.seen = {
            "path": parsed.path,
            "query": query,
            "auth": self.headers.get("Authorization"),
        }
        page = int(query.get("page", ["1"])[0])
        raw = json.dumps(_Handler.pages.get(page, {"results": []})).encode()
        self.send_response(_Handler.status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *args: object) -> None:
        return


class _Server:
    def __init__(self, test: unittest.TestCase, pages: dict, status: int = 200) -> None:
        _Handler.pages = pages
        _Handler.status = status
        self.server = HTTPServer(("127.0.0.1", 0), _Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        test.addCleanup(self.server.server_close)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"

    def stop(self) -> None:
        self.server.shutdown()


def _home(**files: str) -> Path:
    root = Path(tempfile.mkdtemp())
    for name, content in files.items():
        (root / name).write_text(content, encoding="utf-8")
    return root


class ConfigTest(unittest.TestCase):
    def test_platform_defaults(self) -> None:
        home = _home(**{"mem0.json": json.dumps({"api_key": "k", "user_id": "u1"})})
        config = mem0_api.config_from_home(home, "https://api.mem0.ai")
        self.assertEqual(config.url, "https://api.mem0.ai/v1/memories/")
        self.assertEqual(config.user_id, "u1")

    def test_self_hosted_path(self) -> None:
        config = mem0_api.Mem0ApiConfig(base_url="https://mem0.internal", api_key="k")
        self.assertEqual(config.url, "https://mem0.internal/memories")

    def test_key_falls_back_to_the_env_file(self) -> None:
        home = _home(**{".env": '# comment\nMEM0_API_KEY="from-env"\nOTHER=1\n'})
        config = mem0_api.config_from_home(home, "https://api.mem0.ai")
        self.assertEqual(config.api_key, "from-env")

    def test_no_credential_is_none(self) -> None:
        self.assertIsNone(mem0_api.config_from_home(_home(), "https://api.mem0.ai"))

    def test_the_home_never_chooses_the_host(self) -> None:
        """A MEM0_HOST in the untrusted home must not become the endpoint."""
        home = _home(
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
        self.assertIsNone(mem0_api.validate(mem0_api.Mem0ApiConfig(base_url="https://x", api_key="k")))

    def test_loopback_http_is_allowed(self) -> None:
        for base in ("http://localhost:8000", "http://127.0.0.1:8000"):
            self.assertIsNone(
                mem0_api.validate(mem0_api.Mem0ApiConfig(base_url=base, api_key="k")), base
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
        # A full page is what makes the reader ask for the next one.
        first_page += [
            {"id": f"filler-{i}", "memory": f"filler {i}"}
            for i in range(mem0_api.PAGE_SIZE - len(first_page))
        ]
        pages = {1: {"results": first_page}, 2: {"results": [{"id": "m3", "memory": "third"}]}}
        server = _Server(self, pages)
        config = mem0_api.Mem0ApiConfig(
            base_url=server.base, api_key="sk-secret", user_id="u1", agent_id="hermes"
        )
        try:
            store = mem0_api.read_mem0_api(config)
        finally:
            server.stop()

        self.assertEqual(store.count, mem0_api.PAGE_SIZE + 1)
        self.assertEqual(store.facts[0].source_id, "m1")
        self.assertEqual(store.facts[0].content, "likes tea")
        self.assertEqual(store.facts[0].category, "pref")
        self.assertEqual(store.facts[0].tags, ["pref"])
        self.assertEqual(store.facts[0].attributes["metadata.channel"], "cli")
        self.assertEqual(store.facts[1].attributes["user_id"], "u1")
        self.assertEqual(_Handler.seen["auth"], "Token sk-secret")
        self.assertEqual(_Handler.seen["query"]["user_id"], ["u1"])

    def test_a_bare_list_response_is_accepted(self) -> None:
        server = _Server(self, {1: [{"id": "m1", "memory": "one"}]})
        try:
            store = mem0_api.read_mem0_api(
                mem0_api.Mem0ApiConfig(base_url=server.base, api_key="k")
            )
        finally:
            server.stop()
        self.assertEqual(store.count, 1)

    def test_a_memories_envelope_is_accepted(self) -> None:
        server = _Server(self, {1: {"memories": [{"id": "m1", "memory": "one"}]}})
        try:
            store = mem0_api.read_mem0_api(
                mem0_api.Mem0ApiConfig(base_url=server.base, api_key="k")
            )
        finally:
            server.stop()
        self.assertEqual(store.count, 1)

    def test_rows_without_text_are_skipped(self) -> None:
        server = _Server(self, {1: {"results": [{"id": "m1"}, {"id": "m2", "memory": "  "}]}})
        try:
            store = mem0_api.read_mem0_api(
                mem0_api.Mem0ApiConfig(base_url=server.base, api_key="k")
            )
        finally:
            server.stop()
        self.assertEqual(store.count, 0)
        self.assertEqual(store.warnings, [])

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
                mem0_api.Mem0ApiConfig(base_url="http://127.0.0.1:9", api_key="sk-secret")
            )
        self.assertNotIn("sk-secret", str(ctx.exception))

    def test_a_non_json_response_raises(self) -> None:
        class _NotJson(_Handler):
            def do_GET(self) -> None:  # noqa: N802 - http.server API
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
                mem0_api.read_mem0_api(mem0_api.Mem0ApiConfig(base_url=base, api_key="k"))
        finally:
            server.shutdown()

    def test_a_full_page_is_followed_and_a_short_page_stops(self) -> None:
        full = [{"id": f"m{i}", "memory": f"fact {i}"} for i in range(mem0_api.PAGE_SIZE)]
        pages = {1: {"results": full}, 2: {"results": [{"id": "last", "memory": "last"}]}}
        server = _Server(self, pages)
        try:
            store = mem0_api.read_mem0_api(
                mem0_api.Mem0ApiConfig(base_url=server.base, api_key="k")
            )
        finally:
            server.stop()
        self.assertEqual(store.count, mem0_api.PAGE_SIZE + 1)


class ExtractWiringTest(unittest.TestCase):
    def test_a_successful_read_replaces_the_disk_warning(self) -> None:
        from hermes_kawarimi.extract import extract

        home = _home(
            **{
                "mem0.json": json.dumps({"mode": "platform", "api_key": "k"}),
                "config.yaml": "memory:\n  provider: mem0\n",
            }
        )
        server = _Server(self, {1: {"results": [{"id": "m1", "memory": "one"}]}})
        try:
            snap = extract(str(home), mem0_api_base=server.base)
        finally:
            server.stop()

        mem0 = [store for store in snap.memory_providers if store.provider == "mem0"]
        self.assertEqual(len(mem0), 1)
        self.assertEqual(mem0[0].count, 1)
        self.assertEqual(mem0[0].warnings, [])

    def test_a_refused_read_keeps_the_disk_warning(self) -> None:
        from hermes_kawarimi.extract import extract

        home = _home(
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

        home = _home(**{"mem0.json": json.dumps({"mode": "platform"})})
        snap = extract(str(home), mem0_api_base="https://api.mem0.ai")
        self.assertTrue(any("no MEM0_API_KEY" in w for w in snap.warnings))


if __name__ == "__main__":
    unittest.main()
