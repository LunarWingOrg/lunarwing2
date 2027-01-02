"""WI#1312: exercise the wrapped server in the candidate's disposable XDG home only."""

import base64
import http.client
import json
import os
import sys
import time
from contextlib import closing
from pathlib import Path
from urllib.parse import urlencode


def request(method: str, path: str) -> tuple[int, object]:
    credentials = f"opencode:{os.environ['OPENCODE_PASSWORD']}".encode()
    auth = "Basic " + base64.b64encode(credentials).decode()
    port = int(os.environ["OPENCODE_SERVE_PORT"])
    with closing(http.client.HTTPConnection("127.0.0.1", port, timeout=10)) as connection:
        connection.request(method, path, headers={"Authorization": auth})
        response = connection.getresponse()
        body = response.read()
        return response.status, json.loads(body) if body else None


def reload_config() -> None:
    # The entrypoint can have both listeners up while serve is still starting.
    deadline = time.monotonic() + 30
    while True:
        status, body = request("POST", "/api/location/reload")
        if status == 204:
            return
        if status != 503 or body != {"code": "service_starting"} or time.monotonic() >= deadline:
            raise RuntimeError(f"could not reload the server base configuration (HTTP {status})")
        time.sleep(0.25)


def check_session_assets(directory: Path) -> None:
    # The asset handler resolves flags at the global config directory. Verify
    # each opt-in reached that location: the release default alone is also off.
    config = directory / "opencode.json"
    query = urlencode({"location[directory]": str(directory)})
    for key in ("session_asset", "all_flags"):
        flags = {key: True}
        with config.open("x", encoding="utf-8") as stream:
            json.dump({"experimental": flags}, stream)
        try:
            reload_config()
            status, entries = request("GET", f"/api/config?{query}")
            if status != 200 or not isinstance(entries, list):
                raise RuntimeError(f"could not read the server base configuration (HTTP {status})")
            if not any(
                entry.get("type") == "document"
                and entry.get("path") == str(config)
                and entry["info"].get("experimental") == flags
                for entry in entries
            ):
                raise RuntimeError(f"server did not load experimental.{key} from {config}")

            # As in upstream session-asset.test.ts, the off check precedes
            # session lookup. A missing session would otherwise return 404.
            status, error = request("GET", "/api/experimental/session/ses_candidate/asset")
            if status != 503 or not isinstance(error, dict) or error.get("service") != "session_asset":
                raise RuntimeError(
                    f"expected session_asset refusal with experimental.{key} (HTTP {status})"
                )
            print(f"ok: session_asset disabled with experimental.{key}=true in server base config")
        finally:
            config.unlink()


if __name__ == "__main__":
    check_session_assets(Path(sys.argv[1]))
