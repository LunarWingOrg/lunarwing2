"""WI#1252: exercise the live checker's verdicts offline with the submitted WAV."""

import base64
import importlib.util
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock
from urllib.error import HTTPError

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "projects/voice-sidecar/scripts/live-voice-check.py"
EVIDENCE = ROOT / "docs/ops/wi1252"
UNKNOWN = "no_such_voice_xyz"

spec = importlib.util.spec_from_file_location("live_voice_check", SCRIPT)
checker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checker)


class LiveVoiceCheckTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        rows = json.loads((EVIDENCE / "names.json").read_text())["names"]
        cls.voices = [row["requested"] for row in rows]
        sample = (EVIDENCE / "sample_af_heart.wav").read_bytes()
        cls.audio = base64.b64encode(sample).decode("ascii")

    def run_check(self, mode, overrides, *, names=None):
        def urlopen(request, *, timeout):
            body = json.loads(request.data)
            if "voice" in body:
                self.assertIsInstance(body["voice"], str)
            voice = body.get("voice")
            if voice in overrides:
                status, payload = overrides[voice]
            elif voice == UNKNOWN:
                status, payload = 400, {"error": "unknown_voice"}
            else:
                status, payload = 200, {"voice": voice or "af_heart", "audio": self.audio}
            raw = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
            response = io.BytesIO(raw)
            if status >= 400:
                raise HTTPError(request.full_url, status, "fixture", {}, response)
            response.status = status
            return response

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            token, voices, out = root / "token", root / "voices.json", root / "out.json"
            token.write_text("offline")
            voices.write_text(json.dumps({"voices": self.voices if names is None else names}))
            argv = [
                str(SCRIPT), "--mode", mode, "--base-url", "http://127.0.0.1",
                "--token-file", str(token), "--voices-json", str(voices), "--out", str(out),
            ]
            with (
                mock.patch.object(sys, "argv", argv),
                mock.patch.object(checker.urllib.request, "urlopen", urlopen),
                mock.patch.object(checker.time, "sleep"),
                redirect_stdout(io.StringIO()) as output,
            ):
                code = checker.main()
            return code, json.loads(out.read_text()), output.getvalue()

    def test_recorded_contract_passes(self):
        code, results, summary = self.run_check("all", {})
        self.assertEqual(code, 0)
        self.assertIn("names: 54/54 PASS", summary)
        self.assertIn("misc: 3/3 PASS", summary)
        self.assertEqual(
            [(row["case"], row["requested"]) for row in results["misc"]],
            [("omitted", "<omitted>"), ("empty", ""), ("unknown", UNKNOWN)],
        )

    def test_misc_regressions_fail_even_when_all_names_pass(self):
        wrong_default = (200, {"voice": "af_alloy", "audio": self.audio})
        cases = [
            (UNKNOWN, (400, {"error": "bad_request"}), "unknown"),
            (UNKNOWN, (503, {"error": "unavailable"}), "unknown"),
            (UNKNOWN, (503, {"error": "unknown_voice"}), "unknown"),
            (UNKNOWN, (400, None), "unknown"),
            (UNKNOWN, (400, b"invalid JSON"), "unknown"),
            (UNKNOWN, (200, {"voice": UNKNOWN, "audio": self.audio}), "unknown"),
            (None, wrong_default, "omitted"),
            ("", wrong_default, "empty"),
            ("", (200, {"voice": "af_heart", "audio": ""}), "empty"),
            (None, (200, b"invalid JSON"), "omitted"),
            (None, (500, {}), "omitted"),
        ]
        for mode in ("misc", "all"):
            for voice, response, case in cases:
                with self.subTest(mode=mode, case=case, status=response[0]):
                    code, results, summary = self.run_check(
                        mode, {voice: response}, names=["af_heart"]
                    )
                    self.assertEqual(code, 1)
                    failed = [r["case"] for r in results["misc"] if r["verdict"] == "FAIL"]
                    self.assertEqual(failed, [case])
                    self.assertIn("misc: 2/3 PASS", summary)
                    self.assertIn(f"FAIL {case} status={response[0]}", summary)

    def test_both_defaults_fail_despite_54_successful_names(self):
        code, _, summary = self.run_check("all", {None: (500, {}), "": (500, {})})
        self.assertEqual(code, 1)
        self.assertIn("names: 54/54 PASS", summary)
        self.assertIn("misc: 1/3 PASS", summary)
        self.assertIn("FAIL omitted status=500", summary)
        self.assertIn("FAIL empty status=500", summary)

    def test_named_failure_survives_successful_misc_checks(self):
        code, _, summary = self.run_check("all", {"af_bella": (500, {})})
        self.assertEqual(code, 1)
        self.assertIn("names: 53/54 PASS", summary)
        self.assertIn("misc: 3/3 PASS", summary)
        self.assertIn("FAIL af_bella status=500", summary)


if __name__ == "__main__":
    unittest.main()
