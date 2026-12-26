"""Offline checks for the OMEMO interop preflight's observable claims."""

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PREFLIGHT = Path(__file__).resolve().parents[1] / "omemo-pq-interop-preflight.py"


class PreflightTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.source = self.root / "src"
        self.source.mkdir()
        self.vendor = self.root / "vendor" / "libsignal-protocol"
        self.vendor.mkdir(parents=True)
        self.library = self.vendor / "lib.rs"
        self.library.write_text("// classical only\n", encoding="utf-8")
        self.client = self.root / "client.apk"

    def run_preflight(self, *args, expected=2, script=PREFLIGHT):
        result = subprocess.run(
            [sys.executable, script, "--source-root", self.source, *args],
            cwd=self.root,
            env={**os.environ, "PATH": str(self.root)},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        self.assertNotIn("READY", result.stdout)
        self.assertIn("no exchange attempted", result.stdout)
        if expected == 2:
            self.assertIn("BLOCKED:", result.stdout)
        else:
            self.assertIn("FAILED:", result.stdout)
            self.assertNotIn("BLOCKED:", result.stdout)
        return " ".join(result.stdout.split())

    def test_missing_inputs_and_no_symbol_matches(self):
        for args in [(), ("--client-path", self.client)]:
            with self.subTest(args=args):
                output = self.run_preflight(*args)
                self.assertIn("ok transcript vectors", output)
                self.assertIn("missing client file", output)
                self.assertIn("missing server tools on PATH", output)
                self.assertIn("vendor text matches none", output)
                self.assertNotIn("missing gates G2/G7", output)

    def test_directory_and_empty_file_are_invalid(self):
        self.client.touch()
        for path in [self.root, self.client]:
            with self.subTest(path=path):
                output = self.run_preflight("--client-path", path)
                self.assertIn("invalid client file", output)
                self.assertIn("unverified device authorization", output)

    def test_all_local_hints_still_cannot_verify_a_peer_or_session(self):
        self.client.write_bytes(b"unverified file")
        tool = self.root / "podman"
        tool.write_text("#!/bin/sh\n: > invoked\n", encoding="utf-8")
        tool.chmod(0o700)
        self.library.write_text(
            "// PQXDH ML-KEM MLKEM Kyber ML-DSA MLDSA SPQR\n", encoding="utf-8"
        )

        output = self.run_preflight("--client-path", self.client)

        self.assertIn("present client file", output)
        self.assertIn("build identity unverified", output)
        self.assertIn("present server tools on PATH podman", output)
        self.assertFalse((self.root / "invoked").exists())
        self.assertIn(
            "vendor text matches kyber, ml-dsa, ml-kem, mldsa, mlkem, pqxdh, spqr", output
        )
        self.assertIn("unverified device authorization", output)
        self.assertIn("unverified disposable XMPP server", output)
        self.assertIn("unverified monocles/pq-omemo-2 compatibility", output)
        self.assertNotIn("missing ", output)

    def test_missing_empty_or_unreadable_vendor_sources_fail(self):
        self.library.write_bytes(b"\xff")
        self.assertIn("failed vendor scan", self.run_preflight(expected=1))
        self.library.unlink()
        self.assertIn("failed vendor scan", self.run_preflight(expected=1))
        self.vendor.rmdir()
        self.assertIn("failed vendor scan", self.run_preflight(expected=1))

    def test_missing_or_failing_vector_verifier_takes_precedence(self):
        script = self.root / PREFLIGHT.name
        script.write_bytes(PREFLIGHT.read_bytes())
        self.assertIn("verifier not found", self.run_preflight(script=script, expected=1))
        verifier = self.root / "verify-omemo-pq-transcripts.py"
        verifier.write_text("raise SystemExit(1)\n", encoding="utf-8")
        output = self.run_preflight(script=script, expected=1)
        self.assertIn("failed transcript vectors", output)
        self.assertNotIn("all three published vectors reproduce", output)


if __name__ == "__main__":
    unittest.main()
