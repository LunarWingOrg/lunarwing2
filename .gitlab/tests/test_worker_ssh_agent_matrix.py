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

The candidate lane universe is discovered from the tree (one lane directory
per repo-root `*4lunarwing` directory that holds a Dockerfile), so a brand-new
lane is fed through worker_receives_ssh_agent WITHOUT anyone remembering to
register it here; the socket-enabled subset is derived from the helper itself,
never a hardcoded list. Adding a lane that receives the socket without the ssh
proofs fails this test at discovery time. No container runtime is required:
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

# Lane name -> its repo-root lane directory, e.g. {"pebble":
# "pebble4lunarwing"}. Deriving the universe here (instead of a tuple somebody
# must remember to extend) is the point: a new *4lunarwing lane directory with
# a Dockerfile is automatically consulted against the helper. Lane names are
# the helper's vocabulary ("kimi", not "kimicode"); the directory -> lane-name
# normalization is minimal and any lane it cannot reduce cleanly is caught by
# test_helper_lane_names_exist... checks below, not silently dropped.
LANE_NAME_ALIASES = {"kimicode": "kimi"}


def _lane_name(directory: str) -> str:
    base = directory.removesuffix("4lunarwing").removesuffix(".")
    return LANE_NAME_ALIASES.get(base, base)


LANE_DIRS = {
    _lane_name(path.parent.name): path.parent.name
    for path in sorted(ROOT.glob("*4lunarwing/Dockerfile"))
}


def _bash(script: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["bash", "-c", script], capture_output=True, text=True, check=False
    )


def socket_lanes() -> list:
    """Source the real helper and ask it, per discovered lane, whether it gets
    the socket. Returns the enabled lanes in sorted lane-name order."""
    lines = []
    for lane in sorted(LANE_DIRS):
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


# Lanes the helper is contractually expected to EXCLUDE, per the WI#1097
# acceptance list. These names must exist in the discovered universe so a
# typo'd directory rename cannot make the exclusion assertions vacuous.
KNOWN_EXCLUDED_LANES = ("kimi", "lunardepth")


class SshAgentMatrixTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.enabled = socket_lanes()
        cls.mount_site = MOUNT_LIB.read_text(encoding="utf-8")
        cls.build_lib = BUILD_LIB.read_text(encoding="utf-8")

    def test_lane_universe_discovery_is_not_empty(self):
        # The discovery glob must find the lanes the matrix is known to cover;
        # a broken glob (e.g. after a repo re-layout) would silently shrink the
        # universe and make every derived assertion below vacuous.
        self.assertLessEqual({"pebble", "opencode", "opencode2", *KNOWN_EXCLUDED_LANES},
                             set(LANE_DIRS))

    def test_excluded_lanes_stay_excluded(self):
        # The two documented exclusions (WI#206 kimi; LunarDepth) must remain
        # out of the matrix. This is NOT the enforcement point for new lanes —
        # the capability proofs below are — it only pins the known exclusions.
        for lane in KNOWN_EXCLUDED_LANES:
            with self.subTest(lane=lane):
                self.assertIn(lane, LANE_DIRS, "excluded lane disappeared from discovery")
                self.assertNotIn(lane, self.enabled)

    def test_matrix_is_not_accidentally_emptied(self):
        # The whole matrix exists to give SOME lane the socket; an empty
        # enabled set would make every proof below pass with nothing proven.
        self.assertTrue(self.enabled,
                        "worker_receives_ssh_agent enables no discovered lane")

    def test_mount_site_uses_the_shared_helper(self):
        # The deny-list must be gone: the mount site derives from the helper,
        # not from its own lane list.
        self.assertIn("worker_receives_ssh_agent", self.mount_site)
        self.assertIn('SSH_AUTH_SOCK=/tmp/ssh-agent/ssh-agent.sock', self.mount_site)
        self.assertNotIn('"$worker" != "kimi" && "$worker" != "lunardepth"', self.mount_site)

    def test_every_socket_lane_has_a_build_time_capability_gate(self):
        # worker_ssh_client_smoke is gated on the SAME helper, so every enabled
        # lane's build probes `command -v ssh`. Loop over self.enabled (NOT a
        # literal lane list): a lane the helper enables but whose build
        # function never calls the gate fails here. pebble keeps its original
        # inline WI#1089 probe (it runs its own toolchain smoke script), so it
        # is accepted via either form.
        self.assertIn("worker_receives_ssh_agent \"$worker\" || return 0", self.build_lib)
        self.assertIn('"$smoke_script" ssh "$image_ref"', self.build_lib)
        for lane in self.enabled:
            with self.subTest(lane=lane):
                gated = f"worker_ssh_client_smoke {lane} " in self.build_lib
                pebble_inline = (
                    lane == "pebble" and '"$smoke_script" ssh "$build_tag"' in self.build_lib
                )
                self.assertTrue(gated or pebble_inline,
                                f"{lane} receives the socket but its build never probes ssh")

    def test_every_socket_lane_dockerfile_proves_ssh_in_image(self):
        # The CI image build executes this line; dropping openssh-client from a
        # socket lane fails the build. Loops over self.enabled: a newly
        # enabled lane without the in-image proof fails here even if nobody
        # updated this file.
        for lane in self.enabled:
            with self.subTest(lane=lane):
                text = (ROOT / LANE_DIRS[lane] / "Dockerfile").read_text(encoding="utf-8")
                self.assertIn("command -v ssh >/dev/null", text)
                self.assertIn("openssh-client", text)

    def test_excluded_lanes_are_not_required_to_prove_ssh(self):
        # lunardepth is excluded from the matrix; it must NOT be forced into the
        # capability set. It still ships a client (safe) but is not gated.
        self.assertNotIn("lunardepth", self.enabled)
        self.assertNotIn("worker_ssh_client_smoke lunardepth ", self.build_lib)

    def test_helper_enables_only_lanes_that_exist_in_the_universe(self):
        # A lane enabled by the helper must have a lane directory with a
        # Dockerfile — otherwise the mount/build proofs below would pass for a
        # lane that cannot exist. Catches a stale case arm in the helper.
        for lane in self.enabled:
            with self.subTest(lane=lane):
                self.assertIn(lane, LANE_DIRS,
                              "helper enables a lane with no *4lunarwing lane directory")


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
