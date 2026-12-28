#!/usr/bin/env python3
"""Drive real create_job prompt jobs through one tenant's LunarWing daemon.

WI#1279 live verification. Every job goes through the real path:
gateway chat -> agent LLM loop -> create_job -> external worker -> live model
provider -> daemon result. No mocks, no direct CLI calls.

Per job it records: job id, UTC start/end, worker lane, duration, terminal
state, and whether the expected marker came back in the job's own events.
"""

import argparse
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request

MARKER_RE = re.compile(r"WI1279-[A-Z0-9-]+")


class HarnessError(RuntimeError):
    """A harness-level failure: setup, auth or transport."""


def read_env_file(path):
    values = {}
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            key, value = line.split("=", 1)
            values[key.strip()] = value.strip().strip('"').strip("'")
    return values


class Gateway:
    def __init__(self, base_url, token, timeout=120):
        self.base_url = base_url.rstrip("/")
        self.token = token
        self.timeout = timeout

    def _request(self, method, path, body=None):
        data = None
        headers = {"Authorization": f"Bearer {self.token}"}
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request(
            f"{self.base_url}{path}", data=data, headers=headers, method=method
        )
        try:
            with urllib.request.urlopen(request, timeout=self.timeout) as response:
                return response.status, response.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()
        except (urllib.error.URLError, OSError) as error:
            raise HarnessError(f"{method} {path} failed: {error}") from error

    def get_json(self, path):
        status, body = self._request("GET", path)
        if status != 200:
            raise HarnessError(f"GET {path} answered {status}: {body[:300]!r}")
        return json.loads(body)

    def post_json(self, path, payload):
        status, body = self._request("POST", path, payload)
        if status not in (200, 202):
            raise HarnessError(f"POST {path} answered {status}: {body[:300]!r}")
        try:
            return json.loads(body)
        except json.JSONDecodeError:
            return {"raw": body.decode("utf-8", "replace")}


def utc_now():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def list_jobs(gateway):
    payload = gateway.get_json("/api/jobs?limit=100")
    return payload.get("jobs", [])


def find_new_job(gateway, worker, known_ids, since):
    for job in list_jobs(gateway):
        if job["id"] in known_ids:
            continue
        if job.get("worker_name") != worker:
            continue
        if job.get("created_at", "") < since:
            continue
        return job
    return None


def approve_gates(gateway, thread_id, seen):
    """Approve every pending gate for this thread that has not been approved."""
    approved = []
    try:
        payload = gateway.get_json("/api/chat/pending-gates")
    except HarnessError:
        return approved
    for gate in payload.get("gates", []):
        request_id = gate.get("request_id")
        if not request_id or request_id in seen:
            continue
        if gate.get("thread_id") != thread_id:
            continue
        seen.add(request_id)
        try:
            gateway.post_json(
                "/api/chat/approval",
                {
                    "request_id": request_id,
                    "action": "always",
                    "thread_id": thread_id,
                },
            )
            approved.append({"request_id": request_id, "tool": gate.get("tool_name")})
        except HarnessError as error:
            approved.append({"request_id": request_id, "error": str(error)})
    return approved


def job_detail(gateway, job_id):
    return gateway.get_json(f"/api/jobs/{job_id}")


def job_terminal_result(gateway, job_id):
    """The `result` event body for one job, or an empty string when absent."""
    chunks = []
    before = None
    for _ in range(20):
        path = f"/api/jobs/{job_id}/events?limit=200"
        if before is not None:
            path += f"&before={before}"
        try:
            payload = gateway.get_json(path)
        except HarnessError:
            break
        events = payload.get("events", [])
        if not events:
            break
        for event in events:
            if event.get("event_type") == "result":
                chunks.append(json.dumps(event.get("data", {}), default=str))
        if not payload.get("has_more"):
            break
        before = payload.get("next_before")
        if before is None:
            break
    return "\n".join(chunks)


def job_events_text(gateway, job_id):
    """Every event body for one job, concatenated, oldest first."""
    chunks = []
    before = None
    for _ in range(20):
        path = f"/api/jobs/{job_id}/events?limit=200"
        if before is not None:
            path += f"&before={before}"
        try:
            payload = gateway.get_json(path)
        except HarnessError:
            break
        events = payload.get("events", [])
        if not events:
            break
        for event in events:
            chunks.append(json.dumps(event.get("data", {}), default=str))
            chunks.append(str(event.get("event_type", "")))
        if not payload.get("has_more"):
            break
        before = payload.get("next_before")
        if before is None:
            break
    return "\n".join(chunks)


def run_one_job(gateway, spec, timeout_secs):
    worker = spec["worker"]
    marker = spec["marker"]
    prompt = spec["prompt"]

    known = {job["id"] for job in list_jobs(gateway)}
    thread = gateway.post_json("/api/chat/thread/new", {})
    thread_id = thread.get("id")
    if not thread_id:
        raise HarnessError(f"thread/new answered no id: {thread}")

    instruction = (
        f"Call the create_job tool now with mode set to exactly \"{worker}\", "
        f"wait=false, title \"{spec['title']}\", and this description: {prompt} "
        "Do not search for extensions, MCP servers, skills or SSH hosts. "
        "Call create_job directly."
    )
    started = utc_now()
    started_monotonic = time.monotonic()
    gateway.post_json(
        "/api/chat/send",
        {
            "content": instruction,
            "thread_id": thread_id,
            "client_turn_id": f"wi1279-{worker}-{int(time.time())}",
        },
    )

    seen_gates = set()
    approvals = []
    job = None
    deadline = started_monotonic + timeout_secs
    while time.monotonic() < deadline and job is None:
        approvals.extend(approve_gates(gateway, thread_id, seen_gates))
        job = find_new_job(gateway, worker, known, started)
        if job is None:
            time.sleep(3)

    record = {
        "worker": worker,
        "title": spec["title"],
        "marker": marker,
        "thread_id": thread_id,
        "dispatched_utc": started,
        "approvals": approvals,
        "job_id": None,
        "state": None,
        "created_at": None,
        "started_at": None,
        "completed_at": None,
        "duration_secs": None,
        "expected_result_found": False,
        "result_evidence": None,
        "terminal_error": None,
        "event_types": [],
        "notes": [],
    }

    if job is None:
        record["state"] = "no_job_created"
        record["notes"].append("create_job never produced a job for this lane")
        record["duration_secs"] = round(time.monotonic() - started_monotonic, 1)
        return record

    job_id = job["id"]
    record["job_id"] = job_id
    record["created_at"] = job.get("created_at")
    record["state"] = job.get("state")

    while time.monotonic() < deadline:
        approvals.extend(approve_gates(gateway, thread_id, seen_gates))
        detail = job_detail(gateway, job_id)
        state = detail.get("state")
        record["state"] = state
        record["started_at"] = detail.get("started_at")
        record["completed_at"] = detail.get("completed_at")
        if state in ("completed", "failed", "cancelled", "canceled"):
            break
        time.sleep(5)

    record["duration_secs"] = round(time.monotonic() - started_monotonic, 1)

    events_text = job_events_text(gateway, job_id)
    record["event_types"] = sorted(
        {line for line in events_text.splitlines() if line and len(line) < 40}
    )

    # The marker string is part of the prompt the daemon stored, so searching
    # every event would also match the echoed instruction. Only the terminal
    # `result` event carries what the worker actually returned.
    terminal = job_terminal_result(gateway, job_id)
    record["terminal_result"] = terminal
    record["expected_result_found"] = marker in terminal
    found = MARKER_RE.search(terminal)
    if found:
        record["result_evidence"] = found.group(0)

    failure_lines = [
        line
        for line in events_text.splitlines()
        if re.search(r"failed|error|Prompt turn|exit", line, re.IGNORECASE)
    ]
    if failure_lines:
        record["terminal_error"] = failure_lines[-1][:400]

    return record


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--tenant", required=True)
    parser.add_argument("--env-file", default="", help="readable copy of the tenant env file")
    parser.add_argument("--plan", required=True, help="JSON file with the job specs")
    parser.add_argument("--out", required=True)
    parser.add_argument("--timeout", type=int, default=1200)
    parser.add_argument("--only", default="", help="comma-separated worker filter")
    args = parser.parse_args()

    env_path = args.env_file or f"/home/{args.tenant}/lunarwing/env/lunarwing.env"
    env = read_env_file(env_path)
    port = env.get("GATEWAY_PORT")
    token = env.get("GATEWAY_AUTH_TOKEN")
    if not port or not token:
        raise HarnessError(f"{env_path} has no GATEWAY_PORT/GATEWAY_AUTH_TOKEN")
    gateway = Gateway(f"http://127.0.0.1:{port}", token)

    with open(args.plan, encoding="utf-8") as handle:
        specs = json.load(handle)

    only = {name for name in args.only.split(",") if name}
    results = []
    for spec in specs:
        if only and spec["worker"] not in only:
            continue
        print(f"[{utc_now()}] dispatching {spec['worker']} {spec['title']}", flush=True)
        try:
            record = run_one_job(gateway, spec, args.timeout)
        except HarnessError as error:
            record = {
                "worker": spec["worker"],
                "title": spec["title"],
                "marker": spec["marker"],
                "state": "harness_error",
                "terminal_error": str(error)[:400],
                "duration_secs": None,
                "expected_result_found": False,
            }
        record["finished_utc"] = utc_now()
        results.append(record)
        print(
            f"[{utc_now()}] {spec['worker']} {spec['title']}: "
            f"state={record.get('state')} marker={record.get('expected_result_found')} "
            f"dur={record.get('duration_secs')}s job={record.get('job_id')}",
            flush=True,
        )
        with open(args.out, "w", encoding="utf-8") as handle:
            json.dump(results, handle, indent=2)

    print(f"wrote {args.out}", flush=True)


if __name__ == "__main__":
    try:
        main()
    except HarnessError as error:
        print(f"HARNESS ERROR: {error}", file=sys.stderr)
        sys.exit(1)
