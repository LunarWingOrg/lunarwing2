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

The enabled lanes come from the production allowlist independently of
Dockerfile discovery. An enabled lane must match a repo-root `*4lunarwing`
Dockerfile and provide the SSH capability proofs. No container runtime is required:
capability resolution is proven by executing the exact `command -v ssh` probe
against a PATH shim, which is the same decision the in-image probe makes.

The mount site is additionally pinned by COUNT, not by a symbol grep: the
socket env var may appear exactly once across the whole mt-admin library, and
that one site must be guarded by worker_receives_ssh_agent. A symbol grep
alone would still pass if a second per-lane mount list were reintroduced
beside the helper.
"""

import os
import pathlib
import re
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
BUILD_LIB = ROOT / "ic/scripts/mt-admin-lib/05-tenant-build.sh"
MOUNT_LIB = ROOT / "ic/scripts/mt-admin-lib/09-worker-config.sh"
LIB_DIR = ROOT / "ic/scripts/mt-admin-lib"
SOCKET_ENV = "SSH_AUTH_SOCK=/tmp/ssh-agent/ssh-agent.sock"

# Lane name -> its repo-root lane directory, e.g. {"pebble":
# "pebble4lunarwing"}. Deriving the universe here (instead of a tuple somebody
# must remember to extend) is the point: a new *4lunarwing lane directory with
# a Dockerfile is automatically consulted against the helper. Lane names are
# the helper's vocabulary ("kimi", not "kimicode"); the directory -> lane-name
# normalization is minimal. Enabled lanes with no match fail validation.
LANE_NAME_ALIASES = {"kimicode": "kimi"}


def _lane_name(directory: str) -> str:
    base = directory.removesuffix("4lunarwing").removesuffix(".")
    return LANE_NAME_ALIASES.get(base, base)


LANE_DIRS = {
    _lane_name(path.parent.name): path.parent.name
    for path in sorted(ROOT.glob("*4lunarwing/Dockerfile"))
}


def socket_lanes(build_lib: pathlib.Path = BUILD_LIB) -> list[str]:
    """Enumerate the production allowlist without consulting Dockerfiles."""
    result = subprocess.run(
        ["bash", "-ec", '. "$1"; worker_ssh_agent_lanes', "bash", str(build_lib)],
        capture_output=True, text=True, check=True,
    )
    return result.stdout.splitlines()


def require_socket_lane_dockerfiles(enabled: list[str]) -> None:
    missing = sorted(set(enabled) - LANE_DIRS.keys())
    if missing:
        raise AssertionError(f"SSH agent lanes without a discovered Dockerfile: {', '.join(missing)}")


def runtime_stage(text: str) -> str:
    """The last `FROM` stage of a Dockerfile: the one the image is built FROM.

    Everything before it is builder scaffolding that never ships, so a proof
    or a package that lives only there proves nothing about the running task
    container. Splitting on the final `FROM` is what makes the capability
    assertion below about the shipped filesystem rather than about the build.
    """
    starts = [match.start() for match in re.finditer(r"(?im)^[ \t]*FROM[ \t]+", text)]
    if not starts:
        raise AssertionError("Dockerfile has no FROM stage to scope to")
    return text[starts[-1]:]


def socket_mount_sites(lib_dir: pathlib.Path = LIB_DIR) -> dict[str, str]:
    """Every mt-admin library line that hands a worker the agent socket.

    Keyed by file name so the caller can assert BOTH that the sole site is
    09-worker-config.sh and that it is the helper-guarded one. Comment lines
    are excluded: only real code may mount the socket.
    """
    sites: dict[str, str] = {}
    for path in sorted(lib_dir.glob("*.sh")):
        for line in path.read_text(encoding="utf-8").splitlines():
            if SOCKET_ENV in line and not line.lstrip().startswith("#"):
                sites.setdefault(path.name, line.strip())
    return sites


def mount_site_is_helper_guarded(source: str) -> bool:
    """True when the socket mount sits inside an `if worker_receives_ssh_agent`
    block rather than behind a per-lane list of its own."""
    guard = re.search(r"if\s+worker_receives_ssh_agent\s+\"\$worker\";\s*then", source)
    mount = source.find(SOCKET_ENV)
    return guard is not None and mount > guard.end()


# Lanes the helper is contractually expected to EXCLUDE, per the WI#1097
# acceptance list. These names must exist in the discovered universe so a
# typo'd directory rename cannot make the exclusion assertions vacuous.
KNOWN_EXCLUDED_LANES = ("kimi", "lunardepth")


class SshAgentMatrixTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.enabled = socket_lanes()
        require_socket_lane_dockerfiles(cls.enabled)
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
                        "the production SSH agent allowlist is empty")

    def test_mount_site_uses_the_shared_helper(self):
        # The deny-list must be gone: the mount site derives from the helper,
        # not from its own lane list.
        self.assertIn("worker_receives_ssh_agent", self.mount_site)
        self.assertIn(SOCKET_ENV, self.mount_site)
        self.assertNotIn('"$worker" != "kimi" && "$worker" != "lunardepth"', self.mount_site)

    def test_socket_mount_exists_once_and_only_behind_the_helper(self):
        # A symbol grep over the library cannot see a SECOND per-lane mount
        # list reintroduced beside the helper (study-lane review finding 1).
        # Count real (non-comment) socket mounts across every mt-admin module:
        # exactly one, in 09-worker-config.sh, guarded by the shared helper.
        sites = socket_mount_sites()
        self.assertEqual(sorted(sites), ["09-worker-config.sh"],
                         f"expected exactly one socket mount site, found {sorted(sites)}")
        self.assertTrue(mount_site_is_helper_guarded(self.mount_site),
                        "the socket mount is not inside an "
                        "`if worker_receives_ssh_agent \"$worker\"` block")

    def test_mount_site_guard_is_rejected_when_the_helper_is_bypassed(self):
        # Negative leg: a mount that precedes the helper guard (or sits outside
        # one) must not pass mount_site_is_helper_guarded, so the assertion
        # above actually discriminates.
        bypassed = (
            'TASK_MOUNTS+=(-e "SSH_AUTH_SOCK=/tmp/ssh-agent/ssh-agent.sock")\n'
            'if worker_receives_ssh_agent "$worker"; then\n'
            "  :\nfi\n"
        )
        self.assertFalse(mount_site_is_helper_guarded(bypassed))
        ungated = f'TASK_MOUNTS+=(-e "{SOCKET_ENV}")\n'
        self.assertFalse(mount_site_is_helper_guarded(ungated))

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
        # updated this file. The proof is read from the FINAL stage only: a
        # client installed in a builder stage is not in the image the task
        # container runs, so a whole-file match would accept an image that
        # cannot use the socket it is handed.
        for lane in self.enabled:
            with self.subTest(lane=lane):
                shipped = runtime_stage((ROOT / LANE_DIRS[lane] / "Dockerfile").read_text(encoding="utf-8"))
                self.assertIn("command -v ssh >/dev/null", shipped)
                self.assertIn("openssh-client", shipped)

    def test_builder_only_ssh_client_is_not_accepted(self):
        # Negative leg for the stage scoping above: an image whose builder
        # stage installs and probes ssh while the shipped runtime stage ships
        # neither must not pass. This is the exact shape a careless
        # "we already install it upstream" refactor produces, and it is the
        # failure the whole-file string match used to accept.
        shipped = runtime_stage(
            "FROM debian:bookworm-slim AS builder\n"
            "RUN apt-get install -y openssh-client && command -v ssh >/dev/null\n"
            "FROM debian:bookworm-slim\n"
            "RUN apt-get install -y ca-certificates git\n"
        )
        self.assertNotIn("command -v ssh >/dev/null", shipped)
        self.assertNotIn("openssh-client", shipped)

    def test_excluded_lanes_are_not_required_to_prove_ssh(self):
        # lunardepth is excluded from the matrix; it must NOT be forced into the
        # capability set. It still ships a client (safe) but is not gated.
        self.assertNotIn("lunardepth", self.enabled)
        self.assertNotIn("worker_ssh_client_smoke lunardepth ", self.build_lib)

    def test_enabled_lane_without_dockerfile_fails_validation(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = pathlib.Path(tmp) / "build.sh"
            fixture.write_text(
                f'. "{BUILD_LIB}"\n'
                "worker_ssh_agent_lanes() { printf '%s\\n' missing-fixture-lane; }\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(AssertionError, "without a discovered Dockerfile: missing-fixture-lane"):
                require_socket_lane_dockerfiles(socket_lanes(fixture))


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


PROBE_SCRIPT = ROOT / ".gitlab/scripts/probe-worker-ssh-client.sh"
# A builder stub that records its argv and fails or succeeds on demand. The
# probe's only output is its exit status, so this is the whole contract.
BUILDER_STUB = """#!/bin/sh
printf '%s\\n' "$*" >>'{log}'
if [ -n "${{PROBE_STUB_FAIL:-}}" ]; then
  echo 'ERROR: process "/bin/sh -c set -eu; command -v ssh" did not complete successfully: exit code: 127' >&2
  exit 1
fi
exit 0
"""


class BuiltImageSshProbeTests(unittest.TestCase):
    """WI#1097 acceptance item 2 / #1128: the gate that probes the BUILT image.

    The PATH shim above proves the `command -v ssh` decision responds to a
    binary's presence; it says nothing about the image that ships. This class
    drives the real probe script against a builder stub, so the gate's lane
    derivation, its generated probe stage, and its failure behaviour are all
    exercised without a container runtime.
    """

    def run_probe(self, lane, *, enabled_lanes=None, builder_fails=False):
        """Run the probe with an isolated builder stub and allow-list.

        `enabled_lanes` overrides the production helper so the derivation is
        observed against a controlled matrix rather than today's three lanes.
        Returns (completed process, recorded builder argv or None).
        """
        with tempfile.TemporaryDirectory(dir=ROOT) as tmp:
            root = pathlib.Path(tmp)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            log = root / "builder-argv.txt"
            builder = bin_dir / "buildctl-daemonless.sh"
            builder.write_text(BUILDER_STUB.format(log=log), encoding="utf-8")
            builder.chmod(0o755)

            env = {
                **os.environ,
                "PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
                "WORKER_SSH_PROBE_BUILDER": str(builder),
            }
            if builder_fails:
                env["PROBE_STUB_FAIL"] = "1"
            if enabled_lanes is not None:
                library = root / "05-tenant-build.sh"
                lanes = " ".join(enabled_lanes)
                library.write_text(
                    "worker_ssh_agent_lanes() {\n"
                    f"  printf '%s\\n' {lanes}\n"
                    "}\n",
                    encoding="utf-8",
                )
                env["WORKER_SSH_PROBE_MT_ADMIN_LIB"] = str(library)

            result = subprocess.run(
                ["sh", str(PROBE_SCRIPT), lane, "registry.invalid/worker-x:tag"],
                capture_output=True, text=True, check=False, env=env, timeout=60,
            )
            argv = log.read_text(encoding="utf-8").strip() if log.exists() else None
            return result, argv

    def test_enabled_lane_probes_the_built_image(self):
        # The gate must actually build a probe stage for a lane that receives
        # the socket, and must pass when the image ships a client.
        result, argv = self.run_probe("pebble", enabled_lanes=["pebble"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIsNotNone(argv, "no probe build ran for an enabled lane")
        self.assertIn("--frontend dockerfile.v0", argv)
        self.assertIn("--no-cache", argv)
        self.assertIn("image-resolve-mode=prefer-local", argv)

    def test_probe_stage_runs_networkless_inside_the_candidate_image(self):
        # The generated probe Dockerfile is the capability claim: FROM the
        # candidate image itself, offline, resolving a binary already present.
        with tempfile.TemporaryDirectory(dir=ROOT) as tmp:
            root = pathlib.Path(tmp)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            captured = root / "probe-dockerfile"
            builder = bin_dir / "buildctl-daemonless.sh"
            builder.write_text(
                "#!/bin/sh\n"
                "# Capture the probe Dockerfile the gate generated. The probe\n"
                "# passes it by basename via --opt filename=, next to the\n"
                "# --local dockerfile= directory.\n"
                "dir=\n"
                "name=\n"
                "while [ \"$#\" -gt 0 ]; do\n"
                "  case \"$1\" in\n"
                "    --local) case \"$2\" in dockerfile=*) dir=\"${2#dockerfile=}\" ;; esac; shift ;;\n"
                "    --opt) case \"$2\" in filename=*) name=\"${2#filename=}\" ;; esac; shift ;;\n"
                "  esac\n"
                "  shift\n"
                "done\n"
                "cat \"$dir/$name\" > \"$PROBE_CAPTURE\"\n"
                "exit 0\n",
                encoding="utf-8",
            )
            builder.chmod(0o755)
            env = {
                **os.environ,
                "PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
                "WORKER_SSH_PROBE_BUILDER": str(builder),
                "PROBE_CAPTURE": str(captured),
            }
            result = subprocess.run(
                ["sh", str(PROBE_SCRIPT), "pebble", "registry.invalid/worker-pebble:t"],
                capture_output=True, text=True, check=False, env=env, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            stage = captured.read_text(encoding="utf-8")
            self.assertIn("FROM registry.invalid/worker-pebble:t AS lunarwing-ssh-probe", stage)
            self.assertIn("RUN --network=none", stage)
            self.assertIn("command -v ssh", stage)
            # A probe that installed anything could pass without proving the
            # image ships a client, which is the whole failure this gate exists
            # to catch.
            self.assertNotIn("apt-get", stage)
            self.assertNotIn("apk ", stage)

    def test_missing_ssh_client_fails_the_gate(self):
        # Negative control (#1128 acceptance): a socket-enabled lane whose
        # built image has no ssh binary must fail the job, not warn.
        result, argv = self.run_probe(
            "opencode", enabled_lanes=["opencode"], builder_fails=True,
        )
        self.assertNotEqual(result.returncode, 0, "the gate passed with no ssh client")
        self.assertIn("ships no usable ssh client", result.stderr)
        self.assertIsNotNone(argv, "the probe must have attempted a build")

    def test_excluded_lane_is_never_probed(self):
        # A lane outside the matrix must not be probed and must not be
        # required to ship a client (kimi / lunardepth exclusions preserved).
        for lane in ("kimi", "lunardepth"):
            with self.subTest(lane=lane):
                result, argv = self.run_probe(lane, enabled_lanes=["pebble"])
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIsNone(argv, f"{lane} was probed despite being outside the matrix")
                self.assertIn("does not receive SSH_AUTH_SOCK", result.stdout)

    def test_lane_set_is_derived_not_hardcoded(self):
        # A lane added to the production allow-list is probed without any edit
        # to this gate: the derivation is the point of WI#1097.
        result, argv = self.run_probe("brandnewlane", enabled_lanes=["brandnewlane"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIsNotNone(argv, "a newly allow-listed lane was not probed")

        # ...and a lane removed from the allow-list stops being probed.
        result, argv = self.run_probe("pebble", enabled_lanes=["opencode"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIsNone(argv, "a lane outside the allow-list was still probed")

    def test_missing_allowlist_helper_fails_closed(self):
        # An unreadable library must fail the job. A probe that silently
        # skipped every lane would be always-green, which is the defect class
        # this whole gate exists to close.
        with tempfile.TemporaryDirectory(dir=ROOT) as tmp:
            env = {
                **os.environ,
                "WORKER_SSH_PROBE_MT_ADMIN_LIB": str(pathlib.Path(tmp) / "absent.sh"),
            }
            result = subprocess.run(
                ["sh", str(PROBE_SCRIPT), "pebble", "registry.invalid/worker-pebble:t"],
                capture_output=True, text=True, check=False, env=env, timeout=60,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("unreadable", result.stderr)

    def test_library_without_the_helper_fails_closed(self):
        # A library that parses but no longer defines worker_ssh_agent_lanes
        # would make the extraction a no-op and every lane would skip.
        with tempfile.TemporaryDirectory(dir=ROOT) as tmp:
            library = pathlib.Path(tmp) / "05-tenant-build.sh"
            library.write_text("# no allow-list helper here\n", encoding="utf-8")
            env = {**os.environ, "WORKER_SSH_PROBE_MT_ADMIN_LIB": str(library)}
            result = subprocess.run(
                ["sh", str(PROBE_SCRIPT), "pebble", "registry.invalid/worker-pebble:t"],
                capture_output=True, text=True, check=False, env=env, timeout=60,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("worker_ssh_agent_lanes was not found", result.stderr)


if __name__ == "__main__":
    unittest.main()
