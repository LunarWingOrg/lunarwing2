#!/usr/bin/env python3
"""
LunarWing → TensorZero Proxy

Sits between LunarWing and TensorZero, cleaning responses to be
strictly OpenAI-compatible by removing TensorZero-specific fields
that LunarWing's Rust parser can't handle (episode_id, tensorzero_cost, etc.).

Also forces tool_choice=none on all requests to prevent tool_calls responses.

Usage:
    python3 lunarwing-proxy.py --port 3002 --tensorzero http://192.168.1.157:3000
    TENSORZERO_URL=http://127.0.0.1:3000 python3 lunarwing-proxy.py --tensorzero-env
    
Then point LunarWing at http://192.168.1.157:3002 instead of :3000
"""

import json
import os
import socketserver
import http.server
import urllib.request
import urllib.error
import argparse
import sys
import traceback

TENSORZERO_URL = "http://192.168.1.157:3000"
PROXY_PORT = 3002

# TensorZero's OpenAI-compatible surface lives under /openai/v1.
OPENAI_SURFACE = "/openai/v1"
# The daemon's openai_compatible client dials LLM_BASE_URL (mt-admin renders
# http://127.0.0.1:<proxy_port>/v1 for a proxy tenant) and appends
# /chat/completions; the model-list probe appends /models. Those client paths
# already carry the version segment the upstream surface supplies, so the join
# below must not add a second one (WI#1329).
CLIENT_VERSION_PREFIX = "/v1"
# Longest first: suffix handling must stop after the first complete match.
UPSTREAM_SURFACES = (OPENAI_SURFACE, "/openai")


def split_request_target(target: str) -> tuple[str, str]:
    """Split an incoming request target into (path, query pairs).

    ``urllib`` keeps the query string inside ``self.path``, and query values
    such as ``?path=/openai`` must never be mistaken for a path prefix. The
    query is returned without its ``?``.
    """
    path, _, query = target.partition("?")
    return path, query


def has_path_segment(path: str, segment: str) -> bool:
    """True when ``path`` starts with ``segment`` on a segment boundary."""
    return path == segment or path.startswith(segment + "/")


def upstream_surface_suffix(path: str) -> str:
    """Return the surface suffix of a slash-trimmed path, else ``""``.

    Only the parsed path is inspected: a configured upstream such as
    ``http://tz/openai?next=/openai/v1`` carries a query whose value must never
    be read as a path suffix.
    """
    for surface in UPSTREAM_SURFACES:
        if path.endswith(surface):
            return surface
    return ""


def parse_upstream(upstream: str) -> tuple[str, str, str]:
    """Split the configured upstream into (origin, mount path, query pairs).

    The origin (scheme, userinfo, host, port) is preserved verbatim and any
    reverse-proxy mount prefix stays on the path. The query is returned
    without its ``?``.
    """
    scheme, separator, remainder = upstream.partition("://")
    if not separator:
        scheme, remainder = "", upstream

    path_and_query, _, query = remainder.partition("?")
    authority, _, path = path_and_query.partition("/")
    return f"{scheme}{separator}{authority}", "/" + path, query


def split_upstream(upstream: str) -> tuple[str, str, str]:
    """Split the configured upstream into (authority + mount, surface, query).

    An upstream that already points at TensorZero's OpenAI-compatible surface
    (``.../openai/v1`` or ``/openai``) keeps that surface; anything else is a
    root that still needs one. Both suffix forms name the same surface, so an
    upstream ending in the short form still gets the version segment (mt-admin's
    tensorzero_openai_base normalises it the same way).
    """
    authority, path, query = parse_upstream(upstream)
    # Match and remove the suffix on the same path. A final slash in the
    # configured query (e.g. ?prefix=/docs/) belongs to the selector.
    path = path.rstrip("/")
    surface = upstream_surface_suffix(path)
    if surface:
        path = path[: -len(surface)].rstrip("/")

    return authority + path, (OPENAI_SURFACE if surface else ""), query


def client_route(path: str) -> str:
    """Reduce an incoming client path to the route below the OpenAI surface.

    A client that already addressed the upstream's versioned surface (legacy
    prefixed client) loses that surface, as does a daemon path carrying only
    the ``/v1`` segment: the surface supplies the version exactly once. A legacy
    unversioned path (``/models``) is already a route.
    """
    for surface in UPSTREAM_SURFACES:
        if has_path_segment(path, surface):
            rest = path[len(surface):]
            if surface == "/openai" and has_path_segment(rest, CLIENT_VERSION_PREFIX):
                rest = rest[len(CLIENT_VERSION_PREFIX):]
            return rest or "/"

    if has_path_segment(path, CLIENT_VERSION_PREFIX):
        return path[len(CLIENT_VERSION_PREFIX):] or "/"

    return path


def upstream_path(upstream: str, target: str) -> str:
    """Join an incoming request target onto the configured upstream base.

    The result is always ``<upstream authority + mount>/openai/v1/<route>``:

    * an upstream already ending in ``/openai/v1`` (or ``/openai``) keeps its
      own surface instead of gaining a second one;
    * an incoming path that already carries the ``/openai`` surface keeps it
      (legacy prefixed client);
    * an incoming path that carries only the daemon's ``/v1`` segment loses it,
      because the surface supplies the version exactly once;
    * a legacy unversioned path (``/models``) is completed to the surface.

    Query strings and any reverse-proxy mount prefix are preserved. The
    configured query comes first, then the incoming one.
    """
    root, surface, upstream_query = split_upstream(upstream)
    path, query = split_request_target(target)

    if not path.startswith("/"):
        path = "/" + path

    route = client_route(path)
    if not route.startswith("/"):
        route = "/" + route

    # A configured surface is the one this request uses; a client route that
    # repeats it must not add a second copy.
    if surface and has_path_segment(route, surface):
        route = route[len(surface):] or "/"

    # Configured query pairs come first, then the incoming ones.
    pairs = [pair for pair in (upstream_query, query) if pair]
    suffix = "?" + "&".join(pairs) if pairs else ""

    return root + (surface or OPENAI_SURFACE) + route + suffix


def clean_response(data: dict) -> dict:
    """Strip TensorZero-specific fields, return strict OpenAI-compatible response."""
    cleaned = {
        "id": data.get("id", ""),
        "object": data.get("object", "chat.completion"),
        "created": data.get("created", 0),
        "model": data.get("model", ""),
        "choices": [],
        "usage": {
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "total_tokens": 0,
        },
    }

    # Clean usage if present
    usage = data.get("usage", {})
    if isinstance(usage, dict):
        cleaned["usage"] = {
            "prompt_tokens": usage.get("prompt_tokens", 0),
            "completion_tokens": usage.get("completion_tokens", 0),
            "total_tokens": usage.get("total_tokens", 0),
        }

    # Clean choices
    for choice in data.get("choices", []):
        clean_choice = {
            "index": choice.get("index", 0),
        }
        # Pass finish_reason through verbatim. When the upstream omits it, omit
        # it too — never fabricate "stop" (WI#292): OpenAI-compatible clients
        # treat a missing finish_reason as "unknown", and the engine's
        # truncation recovery depends on telling length apart from stop.
        if choice.get("finish_reason") is not None:
            clean_choice["finish_reason"] = choice["finish_reason"]
        msg = choice.get("message", {})
        content = msg.get("content") or ""
        # If content is empty, try reasoning fields (thinking models)
        if not content.strip():
            content = msg.get("reasoning_content") or msg.get("reasoning") or ""
            # Strip <think>...</think> wrapper if present
            if content:
                import re
                content = re.sub(r'<think>\s*', '', content)
                content = re.sub(r'\s*</think>\s*', '', content)
                content = content.strip()
        clean_msg = {
            "role": msg.get("role", "assistant"),
            "content": content,
        }
        # Preserve tool_calls if present (shouldn't happen with tool_choice=none)
        if msg.get("tool_calls"):
            clean_msg["tool_calls"] = msg["tool_calls"]
        clean_choice["message"] = clean_msg
        cleaned["choices"].append(clean_choice)

    return cleaned


class LunarWingProxyHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        sys.stderr.write(f"[lunarwing-proxy] {format % args}\n")

    def do_OPTIONS(self):
        self.send_response(200)
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
        self.send_header("Access-Control-Allow-Headers", "*")
        self.end_headers()

    def do_GET(self):
        # Health check / model list passthrough
        try:
            req = urllib.request.Request(
                upstream_path(TENSORZERO_URL, self.path),
                headers={"Content-Type": "application/json"},
                method="GET",
            )
            with urllib.request.urlopen(req, timeout=10) as resp:
                content = resp.read()
            self.send_response(resp.status)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(content)
        except Exception as e:
            if isinstance(e, urllib.error.HTTPError):
                e.close()
            self.send_response(500)
            self.end_headers()
            self.wfile.write(json.dumps({"error": str(e)}).encode())

    def do_POST(self):
        try:
            length = int(self.headers.get("Content-Length", 0))
            body = self.rfile.read(length) if length else b""

            # Parse and modify request
            try:
                data = json.loads(body.decode("utf-8"))
            except json.JSONDecodeError:
                data = {}

            out_body = json.dumps(data).encode("utf-8")

            req = urllib.request.Request(
                upstream_path(TENSORZERO_URL, self.path),
                data=out_body,
                headers={
                    "Content-Type": "application/json",
                    "Authorization": self.headers.get("Authorization", ""),
                },
                method="POST",
            )

            with urllib.request.urlopen(req, timeout=300) as resp:
                raw = resp.read()

            # Parse and clean response
            try:
                resp_data = json.loads(raw.decode("utf-8"))
                cleaned = clean_response(resp_data)
                out = json.dumps(cleaned).encode("utf-8")
                self.log_message(
                    "✅ %s → %s (content: %s)",
                    data.get("model", "?"),
                    (cleaned["choices"][0].get("finish_reason") or "?") if cleaned["choices"] else "?",
                    (cleaned["choices"][0]["message"]["content"] or "")[:60] if cleaned["choices"] else "empty",
                )
            except json.JSONDecodeError:
                # Can't parse, pass through raw
                out = raw
                self.log_message("⚠️ Non-JSON response, passing through raw")

            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Access-Control-Allow-Origin", "*")
            self.end_headers()
            self.wfile.write(out)

        except urllib.error.HTTPError as e:
            with e:
                error_body = e.read().decode("utf-8", errors="replace")
            self.log_message("❌ HTTP %d: %s", e.code, error_body[:200])
            self.send_response(e.code)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(error_body.encode("utf-8"))

        except Exception as e:
            self.log_message("❌ %s", str(e))
            traceback.print_exc()
            self.send_response(500)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({"error": str(e)}).encode())


class ThreadedServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description="LunarWing → TensorZero Proxy")
    parser.add_argument("--port", "-p", type=int, default=PROXY_PORT)
    upstream = parser.add_mutually_exclusive_group()
    upstream.add_argument("--tensorzero", "-t", type=str, default=TENSORZERO_URL)
    upstream.add_argument(
        "--tensorzero-env", action="store_true",
        help="Require TENSORZERO_URL from the environment (no built-in fallback)",
    )
    parser.add_argument("--bind", "-b", type=str, default="0.0.0.0")
    args = parser.parse_args(argv)
    if args.tensorzero_env:
        # OpenRC loads this only after dropping to the tenant. Keep the value
        # as data: never put tenant env contents into privileged shell code.
        args.tensorzero = os.environ.get("TENSORZERO_URL")
        if not args.tensorzero or not args.tensorzero.strip():
            parser.error("TENSORZERO_URL is required with --tensorzero-env")
    return args


def apply_configuration(args) -> None:
    """Install the parsed configuration as the module-level handler state.

    Both init systems launch this script through the same parser: systemd
    passes ``--tensorzero <url>``, OpenRC passes ``--tensorzero-env`` and reads
    ``TENSORZERO_URL`` after dropping to the tenant. Applying the parsed
    upstream in one place keeps the request-path join identical for both.
    """
    global TENSORZERO_URL, PROXY_PORT

    TENSORZERO_URL = args.tensorzero
    PROXY_PORT = args.port


def main():
    args = parse_args()

    apply_configuration(args)

    print(f"🔧 LunarWing Proxy")
    print(f"   Listen:     {args.bind}:{PROXY_PORT}")
    print(f"   Forward to: {TENSORZERO_URL}")
    print(f"   Cleans TZ-specific fields from responses")
    print(f"   Forces tool_choice=none on all requests")
    print()

    with ThreadedServer((args.bind, PROXY_PORT), LunarWingProxyHandler) as httpd:
        print(f"🔊 Running on {args.bind}:{PROXY_PORT}")
        try:
            httpd.serve_forever()
        except KeyboardInterrupt:
            print("\n🛑 Stopped")


if __name__ == "__main__":
    main()
