#!/usr/bin/env python3
"""
health_server.py — Lightweight HTTP health-check endpoint (port 8443).

Endpoints:
  GET /health  →  200 {"status":"ok", ...}
  GET /ready   →  200 {"ready": true}  or  503 {"ready": false}
  GET /config  →  200 {"ok": bool, ...} — effective LLM baseURL vs the render
"""

import argparse
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "scripts"))
import config_integrity

START_TIME = time.time()
WS_STATE_FILE = os.environ.get("WS_STATE_FILE", "/tmp/lunarwing_ws_state.json")

def _uptime() -> float:
    return round(time.time() - START_TIME, 2)

def _build_health() -> dict:
    return {
        "status": "ok",
        "uptime_seconds": _uptime(),
        "mode": os.environ.get("CODEX_MODE", "websocket"),
        "version": os.environ.get("CODEX_VERSION", "opencode2-worker-1.0.0"),
        "worker_id": os.environ.get("LUNARWING_WORKER_ID", "worker-opencode2-01"),
        # Pinned upstream opencode ref baked into the image at build time
        # (Dockerfile OPENCODE_REF). "unknown" when running outside the image.
        "opencode_ref": os.environ.get("OPENCODE_IMAGE_REF", "unknown"),
    }

def _load_ws_state() -> dict | None:
    try:
        with open(WS_STATE_FILE, encoding="utf-8") as handle:
            return json.load(handle)
    except FileNotFoundError:
        return None
    except json.JSONDecodeError:
        return {"ready": False, "error": "invalid websocket state file"}

def _build_ready() -> tuple[dict, int]:
    mode = os.environ.get("CODEX_MODE", "websocket")
    body = {"ready": True, "uptime_seconds": _uptime(), "mode": mode}

    if mode != "websocket":
        return body, 200

    ws_state = _load_ws_state()
    if ws_state is None:
        body["ready"] = False
        body["websocket"] = {"ready": False, "error": "state unavailable"}
        return body, 503

    ready = bool(ws_state.get("ready"))
    body["ready"] = ready
    body["websocket"] = ws_state
    status = 200 if ready else 503
    return body, status

class HealthHandler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def _send_json(self, status: int, body: dict) -> None:
        payload = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_GET(self):
        path = self.path.split("?")[0]

        if path in ("/", ""):
            self.send_response(302)
            self.send_header("Location", "/health")
            self.end_headers()

        elif path == "/health":
            self._send_json(200, _build_health())

        elif path == "/ready":
            body, status = _build_ready()
            self._send_json(status, body)

        elif path == "/config":
            # WI#1039: re-read per request — the file is agent-writable and a
            # project document can outrank it, so a boot-time answer goes stale.
            self._send_json(*self._config_report())

        else:
            self._send_json(404, {"error": "not found", "path": path})

    def _config_report(self) -> tuple[int, dict]:
        """Resolve the report, answering 500 rather than dropping the socket.

        The config and record are agent-writable; an unexpected raise would
        otherwise close the connection with no HTTP response at all, which a
        probe reads as an infra flake instead of a finding (WI#1047).
        """
        try:
            report = config_integrity.resolve(dict(os.environ))
        except Exception as exc:  # noqa: BLE001 - a probe answer must exist
            return 500, {"ok": False, "error": f"config resolution failed: {exc}"}
        return (200 if report.get("ok") else 409), report


def main() -> None:
    parser = argparse.ArgumentParser(description="OpenCode 2 worker health server")
    parser.add_argument("--port", type=int, default=8443, help="Listen port (default 8443)")
    # WI#1120: loopback by default. Every consumer of this server probes it
    # over container loopback (image HEALTHCHECK, Quadlet HealthCmd, OpenRC
    # `curl 127.0.0.1:$HEALTH_PORT`), and /config discloses the tenant's LLM
    # endpoint topology with no authentication, so a 0.0.0.0 default put that
    # answer on every peer of the tenant's worker egress network.
    parser.add_argument("--host", default="127.0.0.1", help="Bind address (default 127.0.0.1)")
    args = parser.parse_args()

    # WI#1047: HTTPServer is single-threaded, so one /config request stuck on
    # a planted FIFO in the agent-writable workspace wedges /health and /ready
    # with it and the container health gate fails. A thread per request keeps
    # the liveness probes answering while a config read is slow or blocked.
    server = ThreadingHTTPServer((args.host, args.port), HealthHandler)
    print(f"[health_server] listening on {args.host}:{args.port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print("[health_server] shutting down", flush=True)
        server.server_close()
        sys.exit(0)

if __name__ == "__main__":
    main()
