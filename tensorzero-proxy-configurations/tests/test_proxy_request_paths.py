"""WI#1329: the proxy must reach <mount>/openai/v1 exactly once per request.

The daemon's openai_compatible client dials LLM_BASE_URL and appends
/chat/completions (rig `completion_path` + `build_uri`); the model-list probe
appends /models (ic/src/llm/models.rs). mt-admin renders
LLM_BASE_URL=http://127.0.0.1:<proxy_port>/v1 for a proxy tenant, so the
incoming path already carries a version segment. The proxy used to concatenate
upstream + "/openai/v1" + incoming path, producing /openai/v1/v1/... (and
/openai/v1/openai/v1/v1/... for an already-suffixed upstream).

These tests start from the actual daemon base shape and assert the destination
path observed by a loopback upstream that only answers the canonical routes.
No tenant, init service or provider is involved.
"""

import contextlib
import http.server
import importlib.util
from itertools import product
import json
import os
from pathlib import Path
import subprocess
import threading
import unittest
from unittest import mock
import urllib.error
import urllib.parse
import urllib.request


SPEC = importlib.util.spec_from_file_location(
    "lunarwing_proxy", Path(__file__).resolve().parents[1] / "lunarwing-proxy.py"
)
proxy = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(proxy)

CHAT_RESPONSE = {
    "id": "fixture-completion",
    "object": "chat.completion",
    "created": 1,
    "model": "fixture-model",
    "choices": [
        {
            "index": 0,
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": "ok"},
        }
    ],
    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
}
MODELS_RESPONSE = {"object": "list", "data": [{"id": "fixture-model"}]}
CHAT_ROUTE = "/chat/completions"
MODELS_ROUTE = "/models"
CHAT_BODY = json.dumps({"model": "fixture-model", "messages": []}).encode()

# (label, mount prefix, upstream surface suffix) — the upstream shapes mt-admin
# and its guide document: a bare gateway root, an already-suffixed URL, and both
# behind a reverse-proxy mount prefix.
UPSTREAM_SHAPES = (
    ("root", "", ""),
    ("root-suffixed", "", "/openai/v1"),
    ("mount", "/tz", ""),
    ("mount-suffixed", "/tz", "/openai/v1"),
)

# The upstream endpoint a mounted gateway publishes when its mount already
# contains the surface: the full prefix must survive in front of every route.
FULL_PREFIX_MOUNT = "/tz/openai"
FULL_PREFIX_UPSTREAM = FULL_PREFIX_MOUNT + "/openai/v1"


def direct_daemon_base(upstream: str) -> str:
    """Use mt-admin's proxy-disabled default, passing the URL as data."""
    root = Path(__file__).resolve().parents[2]
    return subprocess.check_output(
        [
            "bash", "-euc", 'source "$1"\ntensorzero_openai_base "$2"',
            "proxy-test", root / "ic/scripts/mt-admin-lib/06-env-generation.sh", upstream,
        ],
        env={"PATH": os.defpath},
        text=True,
        timeout=5,
    ).rstrip("\n")


def daemon_chat_url(base_url: str) -> str:
    """The path rig builds for a chat completion against ``base_url``."""
    return base_url.rstrip("/") + CHAT_ROUTE


def daemon_models_url(base_url: str) -> str:
    """The path ic/src/llm/models.rs builds for a model listing."""
    return base_url.rstrip("/") + MODELS_ROUTE


def fetch(url: str) -> int:
    with urllib.request.urlopen(url, timeout=5) as response:
        response.read()
        return response.status


def post(url: str) -> int:
    request = urllib.request.Request(
        url,
        data=CHAT_BODY,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=5) as response:
        response.read()
        return response.status


class RecordingUpstream:
    """Loopback upstream that answers only the canonical TensorZero routes."""

    def __init__(self, mount: str):
        self.mount = mount
        self.paths = []
        self.server = http.server.HTTPServer(("127.0.0.1", 0), self._handler())
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def root(self) -> str:
        return f"http://127.0.0.1:{self.server.server_port}"

    def canonical(self, route: str) -> str:
        return f"{self.mount}/openai/v1{route}"

    def _handler(self):
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                fixture._respond(self, "GET", MODELS_ROUTE, MODELS_RESPONSE)

            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                self.rfile.read(length)
                fixture._respond(self, "POST", CHAT_ROUTE, CHAT_RESPONSE)

            def log_message(self, *_args):
                pass

        return Handler

    def _respond(self, handler, method, route, payload):
        self.paths.append(handler.path)
        expected = self.canonical(route)
        observed = handler.path.split("?", 1)[0]
        body = json.dumps(payload).encode()
        if observed != expected:
            handler.send_response(404)
            handler.end_headers()
            handler.wfile.write(b'{"error":"unexpected path"}')
            return
        handler.send_response(200)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(body)))
        handler.end_headers()
        handler.wfile.write(body)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_exc):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        return False


@contextlib.contextmanager
def running_proxy():
    """An in-process proxy listener on an OS-assigned loopback port."""

    class QuietProxy(proxy.LunarWingProxyHandler):
        def log_message(self, *_args):
            pass

    server = proxy.ThreadedServer(("127.0.0.1", 0), QuietProxy)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


@contextlib.contextmanager
def configured_upstream(mode: str, upstream: str):
    """Apply one of the two real proxy configuration modes to the handler.

    systemd launches the script with ``--tensorzero <url>``; OpenRC launches it
    with ``--tensorzero-env`` and supplies ``TENSORZERO_URL`` from proxy.env
    after dropping to the tenant.
    """
    previous = (proxy.TENSORZERO_URL, proxy.PROXY_PORT)
    if mode == "cli":
        environment = {}
        argv = ["--tensorzero", upstream]
    else:
        environment = {"TENSORZERO_URL": upstream}
        argv = ["--tensorzero-env"]
    try:
        with mock.patch.dict(os.environ, environment, clear=True):
            proxy.apply_configuration(proxy.parse_args(argv))
        yield proxy.TENSORZERO_URL
    finally:
        proxy.TENSORZERO_URL, proxy.PROXY_PORT = previous


class UpstreamPathJoinTests(unittest.TestCase):
    """Pure join matrix: no listener, no upstream."""

    def test_documented_daemon_paths_reach_the_surface_once(self):
        for label, mount, suffix in UPSTREAM_SHAPES:
            upstream = f"https://tz.example.test{mount}{suffix}"
            for route in (CHAT_ROUTE, MODELS_ROUTE):
                with self.subTest(shape=label, route=route):
                    self.assertEqual(
                        proxy.upstream_path(upstream, f"/v1{route}"),
                        f"https://tz.example.test{mount}/openai/v1{route}",
                    )

    def test_legacy_client_paths_keep_working(self):
        upstream = "https://tz.example.test/tz"
        for target, expected in (
            ("/models", "/tz/openai/v1/models"),
            ("/chat/completions", "/tz/openai/v1/chat/completions"),
            ("/openai/v1/models", "/tz/openai/v1/models"),
            ("/openai/v1/chat/completions", "/tz/openai/v1/chat/completions"),
            ("/openai/models", "/tz/openai/v1/models"),
        ):
            with self.subTest(target=target):
                self.assertEqual(
                    proxy.upstream_path(upstream, target),
                    f"https://tz.example.test{expected}",
                )

    def test_suffixed_upstream_does_not_gain_a_second_surface(self):
        upstream = "https://tz.example.test/openai/v1"
        self.assertEqual(
            proxy.upstream_path(upstream, "/openai/v1/models"),
            "https://tz.example.test/openai/v1/models",
        )

    def test_trailing_slash_forms_and_query_strings_are_preserved(self):
        for upstream in (
            "https://tz.example.test",
            "https://tz.example.test/",
            "https://tz.example.test//",
            "https://tz.example.test/openai/v1/",
            "https://tz.example.test/openai/v1//",
            "https://tz.example.test/openai",
            "https://tz.example.test/openai//",
        ):
            with self.subTest(upstream=upstream):
                self.assertEqual(
                    proxy.upstream_path(upstream, "/v1/models?limit=2"),
                    "https://tz.example.test/openai/v1/models?limit=2",
                )

    def test_query_value_never_reads_as_a_path_prefix(self):
        self.assertEqual(
            proxy.upstream_path("https://tz.example.test", "/v1/models?path=/openai"),
            "https://tz.example.test/openai/v1/models?path=/openai",
        )

    def test_configured_query_value_never_reads_as_a_path_suffix(self):
        """Suffix handling applies to the parsed path only."""
        for mode in ("cli", "env"):
            with self.subTest(mode=mode):
                with configured_upstream(mode, "http://openai?next=/openai/v1"):
                    self.assertEqual(
                        proxy.upstream_path(proxy.TENSORZERO_URL, "/v1/models"),
                        "http://openai/openai/v1/models?next=/openai/v1",
                    )

    def test_host_survives_the_join_without_dns(self):
        """A single-label host needs no DNS: assert it before sending."""
        for mode in ("cli", "env"):
            with self.subTest(mode=mode):
                with configured_upstream(mode, "http://openai"):
                    joined = proxy.upstream_path(proxy.TENSORZERO_URL, "/models?x=1")
                parsed = urllib.parse.urlsplit(joined)
                self.assertEqual(parsed.netloc, "openai")
                self.assertEqual(parsed.path, "/openai/v1/models")
                self.assertEqual(parsed.query, "x=1")

    def test_full_prefix_upstream_keeps_every_segment(self):
        """A mount that already contains the surface keeps its full prefix."""
        upstream = f"https://tz.example.test{FULL_PREFIX_UPSTREAM}"
        for target, route in (
            ("/v1" + MODELS_ROUTE, MODELS_ROUTE),
            (MODELS_ROUTE, MODELS_ROUTE),
            ("/openai/v1" + MODELS_ROUTE, MODELS_ROUTE),
            ("/v1" + CHAT_ROUTE, CHAT_ROUTE),
        ):
            with self.subTest(target=target):
                self.assertEqual(
                    proxy.upstream_path(upstream, target), upstream + route
                )

    def test_short_openai_upstream_still_gets_the_version_segment(self):
        self.assertEqual(
            proxy.upstream_path("https://tz.example.test/openai", "/models"),
            "https://tz.example.test/openai/v1/models",
        )

    def test_configured_and_incoming_queries_join_once(self):
        self.assertEqual(
            proxy.upstream_path("https://tz.example.test?a=1", "/v1/models?b=2"),
            "https://tz.example.test/openai/v1/models?a=1&b=2",
        )
        self.assertEqual(
            proxy.upstream_path("https://tz.example.test/openai/v1?a=1", "/models"),
            "https://tz.example.test/openai/v1/models?a=1",
        )

    def test_only_a_whole_version_segment_is_stripped(self):
        self.assertEqual(
            proxy.upstream_path("https://tz.example.test", "/v1beta/models"),
            "https://tz.example.test/openai/v1/v1beta/models",
        )


class ProxiedRequestPathTests(unittest.TestCase):
    """End-to-end path assertions through both proxy configuration modes."""

    def test_daemon_base_reaches_canonical_upstream(self):
        for mode in ("cli", "env"):
            for label, mount, suffix in UPSTREAM_SHAPES:
                with self.subTest(mode=mode, shape=label):
                    with RecordingUpstream(mount) as upstream:
                        configured = upstream.root + mount + suffix
                        with running_proxy() as listener, configured_upstream(
                            mode, configured
                        ):
                            base = f"{listener}/v1"
                            self.assertEqual(post(daemon_chat_url(base)), 200)
                            self.assertEqual(fetch(daemon_models_url(base)), 200)
                        self.assertEqual(
                            upstream.paths,
                            [
                                upstream.canonical(CHAT_ROUTE),
                                upstream.canonical(MODELS_ROUTE),
                            ],
                        )

    def test_legacy_client_paths_reach_canonical_upstream(self):
        for mode in ("cli", "env"):
            for target, route in (
                ("/models", MODELS_ROUTE),
                ("/openai/v1/models", MODELS_ROUTE),
            ):
                with self.subTest(mode=mode, target=target):
                    with RecordingUpstream("") as upstream:
                        with running_proxy() as listener, configured_upstream(
                            mode, upstream.root
                        ):
                            self.assertEqual(fetch(listener + target), 200)
                        self.assertEqual(upstream.paths, [upstream.canonical(route)])

    def test_query_string_reaches_the_upstream_unchanged(self):
        with RecordingUpstream("/tz") as upstream:
            with running_proxy() as listener, configured_upstream(
                "env", upstream.root + "/tz"
            ):
                self.assertEqual(fetch(f"{listener}/v1/models?limit=2"), 200)
            self.assertEqual(
                upstream.paths, [f"{upstream.canonical(MODELS_ROUTE)}?limit=2"]
            )

    def test_trailing_slashes_are_trimmed_only_from_the_upstream_path(self):
        cases = (
            ("//", "tenant=a"),
            ("", "prefix=/docs/"),
            ("", "prefix=/"),
            ("//", "prefix=/docs/"),
        )
        with RecordingUpstream("/tz") as upstream, running_proxy() as listener:
            base = f"{listener}/v1"
            for mode, surface, (slashes, query) in product(
                ("cli", "env"), ("/openai/v1", "/openai"), cases
            ):
                configured = f"{upstream.root}/tz{surface}{slashes}?{query}"
                with self.subTest(mode=mode, upstream=configured), configured_upstream(
                    mode, configured
                ):
                    upstream.paths.clear()
                    self.assertEqual(fetch(daemon_models_url(base) + "?limit=2"), 200)
                    self.assertEqual(post(daemon_chat_url(base) + "?limit=2"), 200)
                    # The fixture accepts any query, so a 200 alone can hide a
                    # changed selector such as prefix=/ becoming prefix=.
                    self.assertEqual(
                        upstream.paths,
                        [
                            f"{upstream.canonical(MODELS_ROUTE)}?{query}&limit=2",
                            f"{upstream.canonical(CHAT_ROUTE)}?{query}&limit=2",
                        ],
                    )

    def test_unexpected_path_is_not_silently_accepted(self):
        with RecordingUpstream("") as upstream:
            with running_proxy() as listener, configured_upstream(
                "cli", upstream.root
            ):
                # POST passes through the upstream 404; GET maps it to 500.
                for request, route, status in (
                    (post, CHAT_ROUTE, 404),
                    (fetch, MODELS_ROUTE, 500),
                ):
                    with self.subTest(route=route):
                        upstream.paths.clear()
                        with self.assertRaises(urllib.error.HTTPError) as raised:
                            request(f"{listener}/v1beta{route}")
                        with raised.exception as error:
                            self.assertEqual(error.code, status)
                        self.assertEqual(upstream.paths, [f"/openai/v1/v1beta{route}"])

    def test_full_prefix_upstream_receives_the_full_prefix(self):
        """The recording fixture mounts /tz/openai and is configured with it."""
        for mode in ("cli", "env"):
            for target, route in (
                ("/v1" + MODELS_ROUTE, MODELS_ROUTE),
                ("/v1" + CHAT_ROUTE, CHAT_ROUTE),
            ):
                with self.subTest(mode=mode, target=target):
                    with RecordingUpstream(FULL_PREFIX_MOUNT) as upstream:
                        configured = upstream.root + FULL_PREFIX_UPSTREAM
                        with running_proxy() as listener, configured_upstream(
                            mode, configured
                        ):
                            request = fetch if target.endswith(MODELS_ROUTE) else post
                            self.assertEqual(request(listener + target), 200)
                        self.assertEqual(upstream.paths, [upstream.canonical(route)])


class ProxyDisabledControlTests(unittest.TestCase):
    """Direct requests use mt-admin's base. test-add-tenant-env-flags.sh covers overrides."""

    def test_direct_upstream_base_reaches_canonical_upstream(self):
        for label, mount, suffix in UPSTREAM_SHAPES:
            with self.subTest(shape=label):
                with RecordingUpstream(mount) as upstream:
                    base = direct_daemon_base(upstream.root + mount + suffix)
                    self.assertEqual(base, upstream.root + mount + "/openai/v1")
                    self.assertEqual(post(daemon_chat_url(base)), 200)
                    self.assertEqual(fetch(daemon_models_url(base)), 200)
                    self.assertEqual(
                        upstream.paths,
                        [
                            upstream.canonical(CHAT_ROUTE),
                            upstream.canonical(MODELS_ROUTE),
                        ],
                    )


if __name__ == "__main__":
    unittest.main()
