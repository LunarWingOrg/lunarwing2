"""Bounded JSON transport for operator-selected migration providers."""

from __future__ import annotations

import json
import urllib.error
import urllib.request
from http.client import HTTPException

MAX_RESPONSE_BYTES = 16 * 1024**2


class ProviderRequestError(Exception):
    """Safe to report without revealing request headers, URL or response body."""


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def request_json(url: str, headers: dict[str, str], body: dict | None = None) -> object:
    headers = {"Accept": "application/json", **headers}
    if body is not None:
        headers["Content-Type"] = "application/json"
    try:
        request = urllib.request.Request(
            url, headers=headers, data=json.dumps(body).encode() if body is not None else None
        )
        opener = urllib.request.build_opener(_NoRedirect)
        with opener.open(request, timeout=30.0) as response:
            raw = response.read(MAX_RESPONSE_BYTES + 1)
    except urllib.error.HTTPError as exc:
        exc.close()
        raise ProviderRequestError(f"HTTP {exc.code}") from exc
    except (OSError, ValueError, HTTPException) as exc:
        raise ProviderRequestError("request failed") from exc
    if len(raw) > MAX_RESPONSE_BYTES:
        raise ProviderRequestError("response exceeded the byte limit")
    try:
        return json.loads(raw.decode("utf-8"))
    except (ValueError, RecursionError) as exc:
        raise ProviderRequestError("response is not JSON") from exc
