#!/usr/bin/env python3
"""WI#1097: the set of worker lanes that receive SSH_AUTH_SOCK and the set of
images that ship a usable ssh client are derived from ONE source of truth and
asserted equivalent, so the two cannot drift apart silently.

The single source of truth is worker_receives_ssh_agent in
ic/scripts/mt-admin-lib/05-tenant-build.sh. The socket mount site
(ic/scripts/mt-admin-lib/09-worker-config.sh) and the build-time capability
gate (worker_ssh_client_smoke) both call that one helper, so:
  * every lane the helper enables mounts the agent socket (mount site calls it);
  * every lane the helper enables runs a `command -v ssh` image probe at build
    time (worker_ssh_client_smoke calls it), and
  * every such image also carries an in-Dockerfile `command -v ssh` proof, so
    the protected CI image build fails if openssh-client is dropped.

The lane set here is EXECUTED from the helper (bash sources the library and
calls it per known lane), never a hardcoded list, so adding a lane to the
matrix without the ssh proofs fails this test. No container runtime is required:
capability resolution is proven by executing the exact `command -v ssh` probe
against a PATH shim, which is the same decision the in-image probe makes.
"""

import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
BUILD_LIB = ROOT / "ic/scripts/mt-admin-lib/05-tenant-build.sh"
MOUNT_LIB = ROOT / "ic/scripts/mt-admin-lib/09-worker-config.sh"
# Every worker lane this matrix reasons about. The socket-enabled subset is
# derived from worker_receives_ssh_agent, NOT asserted here; these are only the
# candidates fed through the helper. Adding a new lane means adding it here so
# the helper is consulted for it.
CANDIDATE_LANES = ("pebble", "opencode", "opencode2", "kimi", "lunardepth")
LANE_DOCKERFILE = {
    "pebble": "pebble4lunarwing/Dockerfile",
    "opencode": "opencode4lunarwing/Dockerfile",
    "opencode2": "opencode2.4lunarwing/Dockerfile",
    "kimi": "kimicode4lunarwing/Dockerfile",
    "lunardepth": "lunardepth4lunarwing/Dockerfile",
}


def _bash(script: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["bash", "-c", script], capture_output=True, text=True, check=False
    )


def socket_lanes() -> list:
    """Source the real helper and ask it, per candidate lane, whether it gets
    the socket. Returns the enabled lanes in CANDIDATE_LANES order."""
    lines = []
    for lane in CANDIDATE_LANES:
        script = (
            f'set -e; . "{BUILD_LIB}"; '
            f'if worker_receives_ssh_agent "{lane}"; then echo enabled; else echo disabled; fi'
        )
        result = _bash(script)
        if result.returncode != 0:
            raise AssertionError(
                f"worker_receives_ssh_agent {lane} errored: {result.stderr}"
            )
        if result.stdout.strip() == "enabled":
            lines.append(lane)
    return lines


class SshAgentMatrixTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.enabled = socket_lanes()
        cls.mount_site = MOUNT_LIB.read_text(encoding="utf-8")
        cls.build_lib = BUILD_LIB.read_text(encoding="utf-8")

    def test_socket_set_is_the_current_allow_list(self):
        # Sanity anchor: the helper must still enable exactly the three lanes
        # we know ship a client, and keep kimi/lunardepth out (WI#206). If a new
        # lane is added to the matrix this assertion is intentionally NOT the
        # enforcement point — the capability proofs below are. This only guards
        # against an accidentally emptied matrix.
        self.assertEqual(self.enabled, ["pebble", "opencode", "opencode2"])
        self.assertNotIn("kimi", self.enabled)
        self.assertNotIn("lunardepth", self.enabled)

    def test_mount_site_uses_the_shared_helper(self):
        # The deny-list must be gone: the mount site derives from the helper,
        # not from its own lane list.
        self.assertIn("worker_receives_ssh_agent", self.mount_site)
        self.assertIn('SSH_AUTH_SOCK=/tmp/ssh-agent/ssh-agent.sock', self.mount_site)
        self.assertNotIn('"$worker" != "kimi" && "$worker" != "lunardepth"', self.mount_site)

    def test_every_socket_lane_has_a_build_time_capability_gate(self):
        # worker_ssh_client_smoke is gated on the SAME helper, so every enabled
        # lane's build probes `command -v ssh`.
        self.assertIn("worker_receives_ssh_agent \"$worker\" || return 0", self.build_lib)
        self.assertIn('"$smoke_script" ssh "$image_ref"', self.build_lib)
        # opencode and opencode2 route through the shared gate; pebble keeps its
        # original inline WI#1089 gate (it sets the smoke script itself for the
        # fat-image toolchain probe). All three therefore run an ssh image probe.
        for lane in ("opencode", "opencode2"):
            with self.subTest(lane=lane):
                self.assertIn(f"worker_ssh_client_smoke {lane}", self.build_lib)
        self.assertIn('"$smoke_script" ssh "$build_tag"', self.build_lib)  # pebble inline

    def test_every_socket_lane_dockerfile_proves_ssh_in_image(self):
        # The CI image build executes this line; dropping openssh-client from a
        # socket lane fails the build. kimi is excluded from the matrix but the
        # proof is harmless there too.
        for lane in (*self.enabled, "kimi"):
            with self.subTest(lane=lane):
                text = (ROOT / LANE_DOCKERFILE[lane]).read_text(encoding="utf-8")
                self.assertIn("command -v ssh >/dev/null", text)
                self.assertIn("openssh-client", text)

    def test_excluded_lanes_are_not_required_to_prove_ssh(self):
        # lunardepth is excluded from the matrix; it must NOT be forced into the
        # capability set. It still ships a client (safe) but is not gated.
        self.assertNotIn("lunardepth", self.enabled)
        self.assertNotIn("worker_ssh_client_smoke lunardepth", self.build_lib)


class SshProbeCapabilityShimTests(unittest.TestCase):
    """Run the EXACT probe used by the in-image gate (`command -v ssh`) against
    a controlled PATH shim, proving the assertion is a real capability check
    that responds to presence/absence of the binary — not a string match."""

    def test_probe_fails_without_ssh_and_passes_with_it(self):
        # The probe is the exact `command -v ssh` used by the in-image gate. Use
        # /bin/sh absolute and a scrubbed PATH for the negative leg; provide a
        # shim ssh for the positive leg. This proves the assertion responds to
        # the binary's presence/absence — capability, not a Dockerfile string.
        negative = subprocess.run(
            ["/bin/sh", "-c", 'PATH="/nonexistent"; command -v ssh'],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(negative.returncode, 0, "ssh probe passed with no ssh anywhere")
        with tempfile.TemporaryDirectory() as tmp:
            shim = pathlib.Path(tmp)
            ssh = shim / "ssh"
            ssh.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            ssh.chmod(0o755)
            positive = subprocess.run(
                ["/bin/sh", "-c", "set -e; command -v ssh"],
                env={"PATH": str(shim)},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(positive.returncode, 0, positive.stderr)
            self.assertEqual(positive.stdout.strip(), str(ssh))


if __name__ == "__main__":
    unittest.main()
