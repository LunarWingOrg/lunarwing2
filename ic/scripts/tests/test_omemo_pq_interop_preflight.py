"""Offline checks for the OMEMO interop preflight's observable claims."""

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PREFLIGHT = Path(__file__).resolve().parents[1] / "omemo-pq-interop-preflight.py"

CLASSICAL_BINDINGS = """\
pub fn session_pre_key_bundle_get_registration_id(bundle: *const T) -> u32;
pub fn session_pre_key_bundle_get_device_id(bundle: *const T) -> i32;
pub fn session_pre_key_bundle_get_pre_key_id(bundle: *const T) -> u32;
pub fn session_pre_key_bundle_get_pre_key(bundle: *const T) -> *mut T;
pub fn session_pre_key_bundle_get_signed_pre_key_id(bundle: *const T) -> u32;
pub fn session_pre_key_bundle_get_signed_pre_key(bundle: *const T) -> *mut T;
pub fn session_pre_key_bundle_get_signed_pre_key_signature(bundle: *const T) -> *const T;
pub fn session_pre_key_bundle_get_identity_key(bundle: *const T) -> *mut T;
"""

TRACKED_ACCESSORS = """\
pub fn session_pre_key_bundle_get_kem_pk(bundle: *const T) -> *mut T;
pub fn session_pre_key_bundle_get_pq_sig(bundle: *const T) -> *const T;
pub fn session_pre_key_bundle_get_ik_sig(bundle: *const T) -> *const T;
"""

POST_QUANTUM_BINDINGS = """\
pub fn signal_pqxdh_process_pre_key_bundle(bundle: *const T);
pub fn signal_kem_encapsulate(public: *const T) -> *mut T;
pub fn signal_ml_kem_768_keypair() -> *mut T;
pub fn signal_ml_dsa_65_sign(message: *const T) -> *mut T;
pub fn signal_spqr_ratchet_step(state: *mut T) -> i32;
pub fn signal_hybrid_identity_create(a: *const T, b: *const T) -> *mut T;
pub fn session_pre_key_bundle_get_registration_id(bundle: *const T) -> u32;
""" + TRACKED_ACCESSORS

INTERFACE_HINTS = {
    "pqxdh key agreement": "pqxdh",
    "kem encapsulation": "kem",
    "ml-kem key material": "ml_kem",
    "ml-dsa signatures": "ml_dsa",
    "post-quantum ratchet": "spqr",
    "hybrid identity": "hybrid",
}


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
        self.bindings = self.root / "vendor" / "libsignal-protocol-sys" / "bindings.rs"
        self.bindings.parent.mkdir(parents=True)
        self.write_bindings(CLASSICAL_BINDINGS)
        self.client = self.root / "client.apk"

    def write_bindings(self, body: str) -> None:
        self.bindings.write_text(body, encoding="utf-8")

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

    def test_classical_bindings_report_no_hints_and_list_accessor_names(self):
        output = self.run_preflight()

        for name in INTERFACE_HINTS:
            self.assertIn(f"unverified {name} text hints: none; requires", output)
        self.assertIn(
            "accessor name matches device_id, identity_key, pre_key, pre_key_id, "
            "registration_id, signed_pre_key, signed_pre_key_id, "
            "signed_pre_key_signature",
            output,
        )
        self.assertIn(
            "tracked names kem_pk: no match, pq_sig: no match, ik_sig: no match", output
        )
        self.assertNotIn("cannot provide", output)

    def test_declarations_and_comments_are_only_text_hints(self):
        comments = "".join(
            f"// {line}\n" for line in POST_QUANTUM_BINDINGS.splitlines()
        )
        for bindings in (POST_QUANTUM_BINDINGS, comments):
            with self.subTest(comments_only=bindings == comments):
                self.write_bindings(bindings)
                output = self.run_preflight()

                self.assertIn("text matches include comments", output)
                for name, term in INTERFACE_HINTS.items():
                    self.assertIn(
                        f"unverified {name} text hints: {term}; requires", output
                    )
                self.assertIn(
                    "tracked names kem_pk: match, pq_sig: match, ik_sig: match", output
                )
                self.assertNotIn("symbol family found", output)
                self.assertNotIn("all fields exposed", output)
                self.assertIn("unverified monocles/pq-omemo-2 compatibility", output)

    def test_three_accessor_names_do_not_establish_bundle_or_kem_support(self):
        self.write_bindings(TRACKED_ACCESSORS)
        output = self.run_preflight()

        self.assertIn(
            "tracked names kem_pk: match, pq_sig: match, ik_sig: match", output
        )
        self.assertIn("unverified kem encapsulation text hints: kem;", output)
        self.assertNotIn("present kem encapsulation", output)
        self.assertNotIn("all fields exposed", output)

    def test_tracked_names_match_individually_as_whole_identifiers(self):
        self.write_bindings(
            "// other_session_pre_key_bundle_get_kem_pk\n"
            "// session_pre_key_bundle_get_pq_sig\n"
            "// session_pre_key_bundle_get_ik_sig_extra\n"
        )
        self.assertIn(
            "tracked names kem_pk: no match, pq_sig: match, ik_sig: no match",
            self.run_preflight(),
        )

    def test_help_describes_optional_bindings_and_exit_codes(self):
        result = subprocess.run(
            [sys.executable, PREFLIGHT, "--help"],
            capture_output=True,
            text=True,
            check=True,
        )
        help_text = " ".join(result.stdout.split())
        self.assertIn("exits 1 if a required check fails", help_text)
        self.assertIn("exits 2 (exchange blocked)", help_text)
        self.assertIn("Section 4 is optional", help_text)
        self.assertIn("unreadable bindings", help_text)

    def test_unreadable_or_missing_bindings_leave_the_gap_unevaluated(self):
        self.bindings.write_bytes(b"\xff")
        for missing in (False, True):
            with self.subTest(missing=missing):
                if missing:
                    self.bindings.unlink()
                output = self.run_preflight()

                self.assertIn(
                    "unverified ffi bindings interface gap not evaluated", output
                )
                self.assertNotIn("text hints:", output)
                self.assertNotIn("tracked names", output)
                self.assertIn("unverified monocles/pq-omemo-2 compatibility", output)

        self.library.write_bytes(b"\xff")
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
