"""Browser regressions for the vendored DOMPurify/marked renderer (WI#1353).

A small local HTTP server serves the committed static UI with the gateway's
own response policy (see `src/channels/web/server.rs`): the real
`Content-Security-Policy`, the `no-cache` index, and the immutable year-long
vendor responses. That is what makes the self-only script policy, the SRI
values and the warm-cache upgrade behaviour observable in a real browser. No
daemon build or LLM is needed.

Run from `ic/`:

    pytest -c tests/e2e/pyproject.toml tests/e2e/scenarios/test_vendor_renderer.py -q
"""

import base64
import hashlib
import json
import mimetypes
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

import pytest
from playwright.async_api import async_playwright, expect

STATIC = Path(__file__).resolve().parents[3] / "src/channels/web/static"
TOKEN = "vendor-test-token"

# Mirrors the header set in src/channels/web/server.rs.
CSP = (
    "default-src 'self'; "
    "script-src 'self'; "
    "style-src 'self' 'unsafe-inline'; "
    "font-src 'self'; "
    "connect-src 'self'; "
    "img-src 'self' data:; "
    "object-src 'none'; "
    "frame-ancestors 'none'; "
    "base-uri 'self'; "
    "form-action 'self'"
)
INDEX_CACHE = "no-cache"
VENDOR_CACHE = "public, max-age=31536000, immutable"

PURIFY_PATH = "/vendor/purify-3.5.3.min.js"
MARKED_PATH = "/vendor/marked-18.4.5.umd.js"
RETIRED_PURIFY_PATH = "/vendor/purify.min.js"
RETIRED_MARKED_PATH = "/vendor/marked.umd.min.js"

# Stand-ins for the pre-upgrade bundles, served only in "legacy" mode. They are
# deliberately not the real libraries: the marker proves which bytes the page
# actually executed.
LEGACY_PURIFY = (
    b"window.DOMPurify={version:'3.2.3',sanitize:function(h){return h;}};"
    b"window.__legacyVendor=true;"
)
LEGACY_MARKED = (
    b"window.marked={parse:function(t){return '<p>'+t+'</p>';}};"
    b"window.__legacyVendor=true;"
)

MESSAGE = (
    "Hello **world**, see [docs](https://example.com).\n\n"
    "```js\nconst x = 1;\n```\n"
)
TOOL_OUTPUT = "Tool `ls` returned:\n\n- alpha\n- beta\n"
XSS = (
    'before <script>window.xssScript = true</script> '
    '<img src=x onerror="window.xssImg = true"> '
    '<svg onload="window.xssSvg = true"></svg> '
    '<iframe src="https://evil.example"></iframe> '
    '<p style="color:red">styled</p> '
    '<a href="javascript:window.xssHref = true">click</a> '
    '<img src=y\nonerror="window.xssSplit = true"> after'
)
HTML_ERROR_PAGE = "<!DOCTYPE html>\n<html><body>502 Bad Gateway</body></html>"


def sri(body: bytes) -> str:
    return "sha384-" + base64.b64encode(hashlib.sha384(body).digest()).decode()


VENDOR_TAG = re.compile(
    r'src="(?P<src>/vendor/[^"]+)"(?P<gap>\s+)integrity="(?P<integrity>[^"]+)"'
)


def legacy_index() -> bytes:
    """The committed index rewritten to the pre-upgrade URLs and hashes."""
    html = (STATIC / "index.html").read_text(encoding="utf-8")
    replacements = {
        PURIFY_PATH: (RETIRED_PURIFY_PATH, LEGACY_PURIFY),
        MARKED_PATH: (RETIRED_MARKED_PATH, LEGACY_MARKED),
    }
    seen: set[str] = set()

    def rewrite(match: re.Match) -> str:
        current = match.group("src")
        if current not in replacements:
            return match.group(0)
        retired, body = replacements[current]
        seen.add(current)
        return (
            f'src="{retired}"{match.group("gap")}'
            f'integrity="{sri(body)}"'
        )

    html = VENDOR_TAG.sub(rewrite, html)
    assert seen == set(replacements), "committed index must reference both versioned URLs"
    return html.encode("utf-8")


class Gateway:
    """Serves the static UI with the gateway's cache and CSP policy."""

    def __init__(self):
        self.mode = "current"  # or "legacy"
        self.blocked: set[str] = set()
        self.poisoned: dict[str, bytes] = {}
        self.requests: list[str] = []
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self._server.gateway = self
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    @property
    def url(self) -> str:
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def stop(self):
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):  # keep pytest output clean
        pass

    def _send(self, status: int, body: bytes, content_type: str, cache: str):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", cache)
        self.send_header("Content-Security-Policy", CSP)
        self.end_headers()
        self.wfile.write(body)

    def _events(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "keep-alive")
        self.end_headers()
        try:
            while True:
                self.wfile.write(b": connected\n\n")
                self.wfile.flush()
                time.sleep(1)
        except (BrokenPipeError, ConnectionResetError, ValueError):
            return

    def _api(self, path: str):
        if path.endswith("/events"):
            self._events()
            return
        payload = {"threads": []} if path == "/api/chat/threads" else {}
        if path == "/api/settings":
            payload = {"settings": {}}
        elif path == "/api/gateway/status":
            payload = {"status": "running"}
        self._send(200, json.dumps(payload).encode(), "application/json", "no-store")

    def _vendor(self, gateway: Gateway, path: str):
        if path in gateway.poisoned:
            self._send(200, gateway.poisoned[path], "application/javascript", VENDOR_CACHE)
            return
        asset = STATIC / path.lstrip("/")
        if not asset.is_file():
            self._send(404, b"Not found", "text/plain", "no-store")
            return
        self._send(200, asset.read_bytes(), "application/javascript", VENDOR_CACHE)

    def do_GET(self):
        gateway: Gateway = self.server.gateway
        path = urlsplit(self.path).path
        gateway.requests.append(path)

        if path.startswith("/api/"):
            self._api(path)
            return
        if path in gateway.blocked:
            self._send(404, b"Not found", "text/plain", "no-store")
            return
        if gateway.mode == "legacy" and path in (RETIRED_PURIFY_PATH, RETIRED_MARKED_PATH):
            body = LEGACY_PURIFY if path == RETIRED_PURIFY_PATH else LEGACY_MARKED
            self._send(200, body, "application/javascript", VENDOR_CACHE)
            return
        if path.startswith("/vendor/"):
            self._vendor(gateway, path)
            return
        if path in ("/", "/index.html"):
            body = legacy_index() if gateway.mode == "legacy" else (STATIC / "index.html").read_bytes()
            self._send(200, body, "text/html; charset=utf-8", INDEX_CACHE)
            return

        asset = STATIC / path.lstrip("/")
        if asset.is_file() and asset.resolve().is_relative_to(STATIC):
            guess = mimetypes.guess_type(str(asset))[0] or "application/octet-stream"
            self._send(200, asset.read_bytes(), guess, INDEX_CACHE)
            return
        self._send(404, b"Not found", "text/plain", "no-store")


@pytest.fixture(scope="session")
async def vendor_browser():
    async with async_playwright() as playwright:
        browser = await playwright.chromium.launch()
        yield browser
        await browser.close()


@pytest.fixture
def gateway():
    server = Gateway()
    yield server
    server.stop()


class Watch:
    """Collects everything that would indicate a broken page.

    Console errors are recorded with the URL of the response that produced
    them when one is available, so a deliberately blocked bundle can be
    filtered out without hiding unrelated failures.
    """

    def __init__(self):
        self.problems: list[str] = []
        self.responses: dict[str, int] = {}

    def failures(self, *allowed_paths: str) -> list[str]:
        return [p for p in self.problems if not any(path in p for path in allowed_paths)]

    def install(self, page, gateway):
        def on_response(response):
            self.responses[response.url] = response.status
            if response.status >= 400:
                self.problems.append(f"http {response.status}: {response.url}")

        def on_console(message):
            if message.type != "error" and "content security policy" not in message.text.lower():
                return
            location = message.location.get("url", "") if message.location else ""
            self.problems.append(f"console.{message.type}: {message.text} [{location}]")

        page.on("pageerror", lambda error: self.problems.append(f"pageerror: {error}"))
        page.on("response", on_response)
        page.on("console", on_console)
        page.on("requestfailed", lambda request: self.problems.append(f"requestfailed: {request.url}"))
        page.on(
            "request",
            lambda request: self.problems.append(f"offsite: {request.url}")
            if not request.url.startswith(gateway.url) else None,
        )


async def open_ui(browser, gateway, authenticate=True):
    """Open the UI with the problem watch installed.

    Authentication goes through the token form rather than `?token=`: the
    auto-auth path in `app.js` touches `_authExpired` before its `let`
    declaration runs, which throws and leaves the UI on the auth screen.
    """
    context = await browser.new_context(viewport={"width": 1280, "height": 900})
    page = await context.new_page()
    watch = Watch()
    watch.install(page, gateway)
    await page.goto(f"{gateway.url}/", wait_until="load")
    if authenticate:
        await page.locator("#token-input").fill(TOKEN)
        await page.locator("#auth-connect-btn").click()
        await expect(page.locator("#auth-screen")).to_be_hidden()
    return context, page, watch


async def render(page, content):
    await page.evaluate("text => addMessage('assistant', text)", content)
    return page.locator("#chat-messages .message.assistant .message-content").last


async def test_vendor_bundles_load_offline_under_self_only_csp(vendor_browser, gateway):
    """Both bundles load same-origin with SRI enforced under script-src 'self'."""
    context, page, watch = await open_ui(vendor_browser, gateway)
    try:
        await expect(page.locator("#auth-screen")).to_be_hidden()
        assert await page.evaluate("typeof DOMPurify.sanitize === 'function'")
        assert await page.evaluate("typeof marked === 'object'")
        assert await page.evaluate("typeof marked.parse === 'function'")
        assert await page.evaluate("DOMPurify.version") == "3.5.3"
        assert PURIFY_PATH in gateway.requests and MARKED_PATH in gateway.requests
        assert watch.problems == [], watch.problems
    finally:
        await context.close()


async def test_rendering_cases_with_upgraded_bundles(vendor_browser, gateway):
    """Normal messages, tool output, links and fenced code render as before."""
    context, page, watch = await open_ui(vendor_browser, gateway)
    try:
        await expect(page.locator("#auth-screen")).to_be_hidden()

        message = await render(page, MESSAGE)
        await expect(message.locator("strong")).to_have_text("world")
        await expect(message.locator("a")).to_have_attribute("href", "https://example.com")
        await expect(message.locator("pre.code-block-wrapper")).to_have_count(1)
        await expect(message.locator("pre code")).to_have_text("const x = 1;\n")
        await expect(message.locator("pre .copy-btn")).to_have_count(1)

        tool_output = await render(page, TOOL_OUTPUT)
        await expect(tool_output.locator("code")).to_have_text("ls")
        await expect(tool_output.locator("li")).to_have_count(2)

        error_page = await render(page, HTML_ERROR_PAGE)
        await expect(error_page).to_have_text(HTML_ERROR_PAGE)
        assert await error_page.locator("*").count() == 0, "error page must stay escaped"
        assert watch.problems == [], watch.problems
    finally:
        await context.close()


async def test_copy_button_copies_fenced_code(vendor_browser, gateway):
    """The injected copy button must still copy the fenced code block."""
    context, page, watch = await open_ui(vendor_browser, gateway)
    try:
        await context.grant_permissions(["clipboard-read", "clipboard-write"])
        await expect(page.locator("#auth-screen")).to_be_hidden()
        message = await render(page, MESSAGE)
        await message.locator("pre .copy-btn").click()
        await expect(message.locator("pre .copy-btn")).to_have_text("Copied!")
        assert await page.evaluate("navigator.clipboard.readText()") == "const x = 1;\n"
        assert watch.problems == [], watch.problems
    finally:
        await context.close()


async def test_disallowed_elements_and_attributes_stay_filtered(vendor_browser, gateway):
    """Sanitization must still drop scripts, handlers, styles and iframes."""
    context, page, watch = await open_ui(vendor_browser, gateway)
    try:
        await expect(page.locator("#auth-screen")).to_be_hidden()
        message = await render(page, XSS)
        await page.wait_for_timeout(300)

        html = (await message.inner_html()).lower()
        for forbidden in ("<script", "<iframe", "<svg", "<style", "onerror", "onload", "style="):
            assert forbidden not in html, f"{forbidden} survived sanitization: {html}"
        assert "javascript:" not in html, f"javascript: URL survived: {html}"

        assert await message.locator("img[onerror], iframe, svg, style").count() == 0
        assert await page.evaluate(
            "window.xssScript === undefined && window.xssImg === undefined"
            " && window.xssSvg === undefined && window.xssSplit === undefined"
            " && window.xssHref === undefined"
        )
        await expect(message).to_contain_text("before")
        await expect(message).to_contain_text("after")
        # The surviving <img> elements keep a bogus src on purpose, so that an
        # unstripped handler would really fire; their 404s are expected.
        expected_404 = (f"{gateway.url}/x", f"{gateway.url}/y")
        assert watch.failures(*expected_404) == [], watch.problems
    finally:
        await context.close()


@pytest.mark.parametrize("missing", [PURIFY_PATH, MARKED_PATH])
async def test_missing_library_falls_back_to_escaped_plain_text(
    vendor_browser, gateway, missing
):
    """A bundle that fails to load must degrade to escaped text, never raw HTML."""
    gateway.blocked.add(missing)
    context, page, watch = await open_ui(vendor_browser, gateway)
    try:
        await expect(page.locator("#auth-screen")).to_be_hidden()
        message = await render(page, XSS)
        html = await message.inner_html()

        assert "<img" not in html and "<script" not in html and "<iframe" not in html
        await expect(message).to_contain_text("<script>window.xssScript = true</script>")
        assert await page.evaluate(
            "window.xssScript === undefined && window.xssImg === undefined"
        )
        # The blocked bundle is the point of the test; nothing else may fail.
        assert watch.failures(missing) == [], watch.problems
    finally:
        await context.close()


async def test_stale_bytes_at_new_url_fail_integrity_and_fall_back(vendor_browser, gateway):
    """SRI must reject mismatched bytes and the renderer must degrade safely.

    This is the failure mode a warm cache would cause if an upgrade changed the
    bytes and the integrity value without changing the URL.
    """
    gateway.poisoned[PURIFY_PATH] = LEGACY_PURIFY
    context, page, watch = await open_ui(vendor_browser, gateway)
    try:
        await expect(page.locator("#auth-screen")).to_be_hidden()
        assert await page.evaluate("typeof DOMPurify === 'undefined'")
        message = await render(page, XSS)
        html = await message.inner_html()
        assert "<img" not in html and "<script" not in html
        await expect(message).to_contain_text("<script>window.xssScript = true</script>")
        assert await page.evaluate("window.xssScript === undefined")
        assert watch.failures(PURIFY_PATH) == [], watch.problems
    finally:
        await context.close()


async def test_upgrade_with_warm_cache_loads_new_bundles(vendor_browser, gateway):
    """A client holding the pre-upgrade assets must load the new bundles.

    Phase 1 serves the pre-upgrade index and bundles at the unversioned URLs,
    priming the browser cache exactly as a returning client would. Phase 2
    serves the upgraded gateway: the retired URLs are gone and the index points
    at the versioned URLs, so the browser must fetch and integrity-check the
    new bytes instead of pairing new HTML with stale immutable scripts.
    """
    gateway.mode = "legacy"
    context, page, watch = await open_ui(vendor_browser, gateway, authenticate=False)
    try:
        await page.wait_for_function("window.__legacyVendor === true")
        assert RETIRED_PURIFY_PATH in gateway.requests
        assert RETIRED_MARKED_PATH in gateway.requests
        gateway.requests.clear()

        gateway.mode = "current"
        await page.goto(f"{gateway.url}/", wait_until="load")
        await page.locator("#token-input").fill(TOKEN)
        await page.locator("#auth-connect-btn").click()
        await expect(page.locator("#auth-screen")).to_be_hidden()

        assert await page.evaluate("DOMPurify.version") == "3.5.3"
        assert await page.evaluate("window.__legacyVendor === undefined")
        assert PURIFY_PATH in gateway.requests and MARKED_PATH in gateway.requests
        assert RETIRED_PURIFY_PATH not in gateway.requests
        assert RETIRED_MARKED_PATH not in gateway.requests

        # The retired bytes are still in the cache and would be served from it
        # on request: the versioned URLs are what keep them out of the page.
        cached = await page.evaluate(
            "url => fetch(url).then(r => r.text())", f"{gateway.url}{RETIRED_PURIFY_PATH}"
        )
        assert "window.__legacyVendor=true" in cached
        assert RETIRED_PURIFY_PATH not in gateway.requests

        message = await render(page, MESSAGE)
        await expect(message.locator("strong")).to_have_text("world")
        await expect(message.locator("pre .copy-btn")).to_have_count(1)
        assert watch.problems == [], watch.problems
    finally:
        await context.close()
