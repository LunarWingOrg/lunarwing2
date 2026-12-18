#!/usr/bin/env python3
"""WI#1212: the OpenCode tool-proxy suites must synchronize on the hub frame.

Both lanes used to wait a fixed 100 ms after `ipcRequest` before asserting on
`hub.sent`, while the client writes in the asynchronous `connect` callback. A
valid request that misses that window fails the suite on a zero-frame
assertion, and a failed assertion stops a protected worker image build
(OpenCode 2 candidate 265011 at `lunarwing_tool_proxy_test.ts:134`).

These tests drive the real suites against real unix sockets under bun, one
case per process, with the selected test client's write delayed, suppressed or
duplicated at the fake hub:

* a delayed valid request passes (the suite waits for the frame),
* a missing frame fails with the bounded diagnostic instead of hanging,
* a duplicate frame still fails the exact-count assertion, so the wait must
  not have weakened any check.

They need a bun binary; they skip on hosts (such as the lint image) without
one. No production relay behaviour, timeout or image gate is exercised.
"""

from __future__ import annotations

import json
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
BUN = shutil.which("bun")
SUITE = "lunarwing_tool_proxy_test.ts"
RUN_TIMEOUT_SECONDS = 120
DELAY_MS = 180

# The single asynchronous write the suite's client performs; WI#1212 delays
# or suppresses only the write whose serialized request carries the marker.
CONNECT_WRITE = r'conn.on("connect", () => conn.write(JSON.stringify(request) + "\n"))'
# The fake hub's only record of a frame; WI#1212 duplicates it on a match.
HUB_PUSH = "this.sent.push(data)"

# (case name, marker in the serialized IPC request, marker in the hub frame)
# v2 carries the two-task close case the CI failure lost; v1 has the other five.
LANES = (
    (
        "opencode2",
        ROOT / "opencode2.4lunarwing" / "scripts",
        (
            ("task-1 call", "call-abc", "call-abc"),
            ("task-2 list", "list", "tool_list"),
            ("task-4 scoped", "call-scoped", "call-scoped"),
            ("task-5 pending", "call-pending", "call-pending"),
            ("task-close-b survives", "call-b-survives", "call-b-survives"),
            ("task-drop", "call-drop", "call-drop"),
        ),
    ),
    (
        "opencode",
        ROOT / "opencode4lunarwing" / "scripts",
        (
            ("task-1 call", "call-abc", "call-abc"),
            ("task-2 list", "list", "tool_list"),
            ("task-4 scoped", "call-scoped", "call-scoped"),
            ("task-5 pending", "call-pending", "call-pending"),
            ("task-drop", "call-drop", "call-drop"),
        ),
    ),
)

# The exact-count assertion the duplicate frame must still break, per lane.
DUPLICATE_CASE = "task-2 list"
MISSING_DIAGNOSTIC = "timed out after 5000 ms waiting for"


def inject(source: str, mode: str, request_marker: str, frame_marker: str) -> str:
    """Return `source` with the selected client write or hub record altered."""
    if source.count(CONNECT_WRITE) != 1:
        raise AssertionError("the suite's connect write is no longer unique")
    js_request = json.dumps(request_marker)
    write = (
        'conn.on("connect", () => {\n'
        '      const line = JSON.stringify(request) + "\\n"\n'
        f"      if (!line.includes({js_request})) {{ conn.write(line); return }}\n"
        f'      if ({json.dumps(mode)} === "suppress") return\n'
        f"      setTimeout(() => conn.write(line), {DELAY_MS})\n"
        "    })"
    )
    patched = source.replace(CONNECT_WRITE, write)
    if mode == "duplicate":
        if patched.count(HUB_PUSH) != 1:
            raise AssertionError("the fake hub's send is no longer unique")
        js_frame = json.dumps(frame_marker)
        patched = patched.replace(
            HUB_PUSH, f"{HUB_PUSH}\n    if (data.includes({js_frame})) {HUB_PUSH}"
        )
    return patched


@unittest.skipUnless(BUN, "bun is not installed on this host")
class ToolProxyFrameSyncTests(unittest.TestCase):
    """One suite copy per case, so a failure names the case that broke."""

    def run_case(self, lane_dir: pathlib.Path, source: str) -> subprocess.CompletedProcess:
        with tempfile.TemporaryDirectory() as scratch:
            scripts = pathlib.Path(scratch) / "scripts"
            shutil.copytree(lane_dir, scripts)
            (scripts / SUITE).write_text(source, encoding="utf-8")
            return subprocess.run(
                [BUN, SUITE],
                cwd=scripts,
                capture_output=True,
                text=True,
                timeout=RUN_TIMEOUT_SECONDS,
            )

    def cases(self):
        for lane, lane_dir, case_list in LANES:
            source = (lane_dir / SUITE).read_text(encoding="utf-8")
            for name, request_marker, frame_marker in case_list:
                yield lane, lane_dir, source, name, request_marker, frame_marker

    def test_unmodified_suites_pass(self):
        for lane, lane_dir, source, _name, _request, _frame in self.cases():
            with self.subTest(lane=lane):
                result = self.run_case(lane_dir, source)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_delayed_write_still_passes(self):
        for lane, lane_dir, source, name, request_marker, frame_marker in self.cases():
            with self.subTest(lane=lane, case=name):
                delayed = inject(source, "delay", request_marker, frame_marker)
                result = self.run_case(lane_dir, delayed)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_missing_frame_fails_with_a_bounded_diagnostic(self):
        for lane, lane_dir, source, name, request_marker, frame_marker in self.cases():
            with self.subTest(lane=lane, case=name):
                suppressed = inject(source, "suppress", request_marker, frame_marker)
                result = self.run_case(lane_dir, suppressed)
                self.assertNotEqual(result.returncode, 0, "a missing frame must fail")
                self.assertIn(MISSING_DIAGNOSTIC, result.stdout + result.stderr)

    def test_duplicate_frame_still_fails_the_exact_count(self):
        for lane, lane_dir, source, name, request_marker, frame_marker in self.cases():
            if name != DUPLICATE_CASE:
                continue
            with self.subTest(lane=lane, case=name):
                duplicated = inject(source, "duplicate", request_marker, frame_marker)
                result = self.run_case(lane_dir, duplicated)
                self.assertNotEqual(result.returncode, 0, "a duplicate frame must fail")
                self.assertNotIn(MISSING_DIAGNOSTIC, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
