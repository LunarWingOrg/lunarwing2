#!/usr/bin/env python3
"""Regression checks for the worker exposure policy guard (WI#357, control 4).

The guard pins "workers must never self-expose" for the opencode lanes in
plain CI: lane config pins, entrypoint invariants, the binary wrapper, the
bridge session ruleset (including deny-after-allow ordering), and the
Dockerfile wiring. These tests run the real script against the real tree
(pass) and against fixture trees with each guard surface broken (fail).
"""

import os
import pathlib
import re
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / ".gitlab" / "scripts" / "check-worker-exposure-policy.sh"
PARSER_DIR = ROOT / ".gitlab" / "go" / "dockerfile-parse"
GO = shutil.which("go")
# WI#738: the guard ends its stderr with this block when a lane suite failed;
# the names follow it, one per line.
NESTED_FAILURE_BLOCK = "ERROR: nested lane test suites failed (WI#738):"

EXECUTOR_RULESET = """
function sessionPermissions() {
  return [
    { action: "shell", resource: "*", effect: "allow" },
    { action: "shell", resource: "*opencode service *", effect: "deny" },
    { action: "shell", resource: "*opencode pair *", effect: "deny" },
    { action: "shell", resource: "*opencode serve *", effect: "deny" },
  ]
}
"""

COMPILE_OUT_COPY = "COPY scripts/compile_out_remote_tunnel.py /build/compile_out_remote_tunnel.py\n"
COMPILE_OUT_RUN = "RUN python3 /build/compile_out_remote_tunnel.py /build/opencode\n"
BUILD_RUN = 'RUN OPENCODE_VERSION="${OPENCODE_VERSION#v}" bun run build -- --single --skip-web-ui\n'
# WI#1331: the --single-only command the protected candidate build died on
# (app-assets.ts wants a Rune Web bundle). The parser must still refuse it.
WEB_UI_BUILD_RUN = 'RUN OPENCODE_VERSION="${OPENCODE_VERSION#v}" bun run build -- --single\n'
READONLY_RUN = "RUN chmod -R a-w /app/scripts /app/config /app/entrypoint.sh /app/entrypoint-split.sh /app/health_server.py /app/agent_comm_protocol.json\n"
DEPENDENCY_MODES_RUN = "RUN chmod -R a-s,a-w /app/node_modules\n"
RUNTIME_SMOKE_RUN = "RUN --network=none bash /app/scripts/runtime_smoke_entrypoint.sh\n"
FILESYSTEM_ASSERTION = "RUN python3 /app/scripts/exposure_policy_assert.py --lane /app --profile opencode2 --image-filesystem\n"
WRAPPER_ANCHOR_ARG = "ARG LUNARWING_WRAPPER_SHA256=\n"
BINARY_SCAN_RUN = (
    "RUN install -D -m 0755 /app/scripts/opencode-exposure-guard.sh /usr/local/bin/opencode \\\n"
    "    && python3 /app/scripts/exposure_policy_assert.py --lane /app --profile opencode2 "
    "--binary /usr/local/lib/opencode2/opencode\n"
)

DOCKERFILE_LINES = (
    "FROM example.invalid/bun AS builder\n",
    COMPILE_OUT_COPY,
    COMPILE_OUT_RUN,
    BUILD_RUN,
    "FROM example.invalid/bun AS runtime\n",
    "COPY --from=builder /out/bin/opencode /usr/local/lib/opencode2/opencode\n",
    BINARY_SCAN_RUN,
    "COPY scripts/ ./scripts/\n",
    "COPY config/ ./config/\n",
    "COPY entrypoint.sh entrypoint-split.sh health_server.py agent_comm_protocol.json ./\n",
    READONLY_RUN,
    DEPENDENCY_MODES_RUN,
    RUNTIME_SMOKE_RUN,
    WRAPPER_ANCHOR_ARG,
    FILESYSTEM_ASSERTION,
    "USER 10003:10003\n",
)


class WorkerExposurePolicyGuardTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.parser_binary = None
        cls.parser_temp = None
        if GO is not None:
            cls.parser_temp = tempfile.TemporaryDirectory(dir=ROOT)
            cls.parser_binary = pathlib.Path(cls.parser_temp.name) / "dockerfile-parse"
            subprocess.run(
                [GO, "build", "-o", str(cls.parser_binary), "."],
                cwd=PARSER_DIR,
                env=os.environ | {
                    "GOTOOLCHAIN": "local",
                    "GOFLAGS": "-mod=readonly",
                    "GOPROXY": "https://proxy.golang.org",
                    "GOSUMDB": "sum.golang.org",
                },
                check=True,
                timeout=120,
            )

    @classmethod
    def tearDownClass(cls):
        if cls.parser_temp is not None:
            cls.parser_temp.cleanup()

    def setUp(self):
        # Fixture trees must live on an exec-capable filesystem: /tmp is
        # mounted noexec on some dev hosts, and bash silently skips a
        # non-executable PATH shim, which turns the fake git into the real
        # one. The repo's own tree is exec-capable everywhere we run.
        temporary = tempfile.TemporaryDirectory(dir=ROOT)
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        # FC-8: TemporaryDirectory is 0700; in root CI the no-git lane's PATH
        # lives under this root while the boot suite drops to uid 10003, which
        # could not traverse a 0700 parent ("Permission denied: 'bash'",
        # ci-config jobs 106699/106728). The fixture must be world-traversable;
        # contents stay 0644/0755, so nothing becomes writable for others.
        self.root.chmod(0o755)
        script_dir = self.root / ".gitlab" / "scripts"
        script_dir.mkdir(parents=True)
        shutil.copy(SCRIPT, script_dir / SCRIPT.name)
        # The guard drives each lane's own checker; every selected lane travels.
        shutil.copytree(
            ROOT / "opencode2.4lunarwing",
            self.root / "opencode2.4lunarwing",
            ignore=shutil.ignore_patterns("node_modules", "__pycache__", "*.pyc"),
        )
        shutil.copytree(
            ROOT / "opencode4lunarwing",
            self.root / "opencode4lunarwing",
            ignore=shutil.ignore_patterns("kimi-cli", "node_modules", "__pycache__"),
        )
        shutil.copytree(
            ROOT / "lunardepth4lunarwing",
            self.root / "lunardepth4lunarwing",
            ignore=shutil.ignore_patterns("node_modules", "__pycache__", "*.pyc", "*.js"),
        )
        # WI#1127: the guard now drives the kimi lane's own assert. The lane
        # must travel with the fixture, or the guard runs against a root with
        # no kimi lane and the nested-guard path turns one missing file into a
        # red ci-config. kimi-cli/ is only a package.json and a lockfile, so it
        # travels too.
        shutil.copytree(
            ROOT / "kimicode4lunarwing",
            self.root / "kimicode4lunarwing",
            ignore=shutil.ignore_patterns("node_modules", "__pycache__", "*.pyc"),
        )
        # WI#1131: the guard now drives the pebble lane's own assert, so the
        # lane must travel with the fixture for the same reason as kimi above.
        # target/ is a build tree and upstream/ a vendored checkout, so both are
        # left behind; the assert only reads src/, scripts/, the Dockerfile and
        # the entrypoints.
        shutil.copytree(
            ROOT / "pebble4lunarwing",
            self.root / "pebble4lunarwing",
            ignore=shutil.ignore_patterns(
                "target", "upstream", "node_modules", "__pycache__", "*.pyc"
            ),
        )
        (self.root / "opencode2.4lunarwing" / "Dockerfile").write_text(
            "".join(DOCKERFILE_LINES), encoding="utf-8"
        )
        (self.root / "opencode2.4lunarwing" / "scripts" / "opencode_task_executor.ts").write_text(
            EXECUTOR_RULESET, encoding="utf-8"
        )

    def run_guard(
        self,
        root: pathlib.Path,
        *,
        without_git: bool = False,
        env_extra: dict | None = None,
    ) -> subprocess.CompletedProcess:
        env = dict(os.environ)
        if without_git:
            # The ci-config image (python:3.12-slim-bookworm) has no git; the
            # guard must resolve the repo root without it (run-79 EI-1). Build
            # a PATH of just the tools the guard needs, with no git in it.
            minimal = self.root / "nogit-bin"
            minimal.mkdir(exist_ok=True)
            # readlink: the lane entrypoints resolve their config alias with
            # `readlink -f` (WI#529 consumer (a)); the image has coreutils, so
            # the guard lane must model that, not a PATH without it (UL-5).
            # sleep/env/timeout: the opencode2 CLI-mode entrypoint cases exec the
            # full entrypoint (health-server settle, credential scrub, run
            # deadline; WI#582), and all three are coreutils in the image too.
            # id: WI#665 split-task coverage exercises the real task-UID check.
            for tool in ("bash", "sh", "python3", "grep", "dirname", "cp", "mkdir",
                         "chmod", "rm", "ln", "date", "readlink", "sleep", "env",
                         "timeout", "id"):
                target = shutil.which(tool)
                if target is None:
                    raise AssertionError(f"required tool {tool!r} not found")
                link = minimal / tool
                if not link.exists():
                    link.symlink_to(target)
            if shutil.which("git", path=str(minimal)):
                raise AssertionError("git reachable in the no-git lane")
            env["PATH"] = str(minimal)
        try:
            result = subprocess.run(
                ["bash", str(root / ".gitlab" / "scripts" / SCRIPT.name)],
                capture_output=True,
                text=True,
                env=env | (env_extra or {}),
                cwd=root,
                timeout=120,
            )
        except subprocess.TimeoutExpired as expired:
            # WI#738: the nested suites' -v output stays in these captured
            # pipes, so a hang inside the guard reported only "timed out after
            # 120 seconds". The exception carries what was captured; its tail
            # ends on the name of the nested test that was running.
            self.fail(self.guard_timeout_diagnostic(expired))
        if result.returncode != 0:
            # WI#738: a fixture mutation below expects one Dockerfile diagnostic,
            # but when the guard's own lane suites fail first the Dockerfile
            # checks never run and that assertion reports only "not found in
            # <the whole nested output>". Name the real cause at the front of
            # stderr so the assertion message leads with it.
            result.stderr = self.nested_failure_diagnostic(result.stderr) + result.stderr
            return result
        if GO is None:
            raise unittest.SkipTest("Go toolchain unavailable; required parser CI job owns this lane")
        parser_result = subprocess.run(
            [str(self.parser_binary), str(root / "opencode2.4lunarwing" / "Dockerfile")],
            capture_output=True,
            text=True,
            env=env | (env_extra or {}),
            cwd=PARSER_DIR,
            timeout=30,
        )
        parser_result.stdout = result.stdout + parser_result.stdout
        parser_result.stderr = result.stderr + parser_result.stderr
        return parser_result

    def run_parser(
        self,
        root: pathlib.Path,
        *,
        env_extra: dict | None = None,
    ) -> subprocess.CompletedProcess:
        """Run the real BuildKit parser alone, with no shell guard (WI#1183).

        The Dockerfile-only cases mutate nothing but the lane Dockerfile, so the
        guard's own lane suites cannot change their verdict — the shell guard ran
        the whole nested corpus 26 times to reach what the prebuilt parser
        reaches in milliseconds. This path keeps the fixture Dockerfile, the
        working directory, the extra environment and the 30s parser timeout, and
        it re-reads the file on every call: nothing is cached across differing
        fixture contents.
        """
        if GO is None:
            # No opt-out: these required cases cannot run at all without the
            # prebuilt parser, so a missing toolchain is a failure, not a skip.
            self.fail(
                "Go toolchain unavailable; the Dockerfile policy cases require the "
                "prebuilt parser (worker-buildkit-parser-policy-guard owns the build)"
            )
        return subprocess.run(
            [str(self.parser_binary), str(root / "opencode2.4lunarwing" / "Dockerfile")],
            capture_output=True,
            text=True,
            env=dict(os.environ) | (env_extra or {}),
            cwd=PARSER_DIR,
            timeout=30,
        )

    @staticmethod
    def guard_timeout_diagnostic(expired: subprocess.TimeoutExpired) -> str:
        """Show where a guard that ran out of time was (WI#738)."""
        def tail(captured: bytes | str | None) -> str:
            # A timed-out run hands back raw bytes, even in text mode.
            if isinstance(captured, bytes):
                captured = captured.decode(errors="replace")
            return (captured or "")[-2000:]

        return (
            f"the guard was still running after {expired.timeout} seconds. The "
            "nested suites run with -v, so the end of stderr names the test it "
            f"was in.\nstdout tail:\n{tail(expired.stdout)}\n"
            f"stderr tail:\n{tail(expired.stderr)}"
        )

    def nested_failure_diagnostic(self, stderr: str) -> str:
        """Front-load the guard's named nested failures (WI#738)."""
        lines = stderr.splitlines()
        start = next(
            (i for i, line in enumerate(lines) if NESTED_FAILURE_BLOCK in line), None
        )
        if start is None:
            return ""
        names = [line.split("ERROR:", 1)[1].strip() for line in lines[start + 1:]
                 if line.startswith("ERROR: ")]
        return (
            "NESTED GUARD FAILURE (WI#738): the guard's own lane suites failed, so "
            "no Dockerfile check ran. Failing suites:\n"
            + "".join(f"  {name}\n" for name in names)
            + "\n"
        )

    def test_real_tree_passes(self):
        result = self.run_guard(ROOT)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("worker exposure policy guard: ok", result.stdout)

    def test_real_tree_passes_without_git(self):
        result = self.run_guard(ROOT, without_git=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("worker exposure policy guard: ok", result.stdout)

    def test_fixture_passes(self):
        result = self.run_guard(self.root)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_fixture_passes_without_git(self):
        result = self.run_guard(self.root, without_git=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_missing_share_pin_fails(self):
        config = self.root / "opencode2.4lunarwing" / "config" / "opencode2.json"
        import json

        data = json.loads(config.read_text())
        del data["share"]
        config.write_text(json.dumps(data))
        result = self.run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn('must pin "share": "disabled"', result.stderr)

    def test_dockerfile_without_wrapper_install_fails(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        dockerfile.write_text(
            dockerfile.read_text().replace(
                "RUN install -D -m 0755 /app/scripts/opencode-exposure-guard.sh /usr/local/bin/opencode",
                "RUN true",
            ),
            encoding="utf-8",
        )
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("no longer installs the exposure-guard wrapper", result.stderr)

    def test_dockerfile_without_compile_out_fails(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        dockerfile.write_text(
            dockerfile.read_text().replace("compile_out_remote_tunnel.py", "nothing.py"),
            encoding="utf-8",
        )
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("compile-out", result.stderr)

    def test_dockerfile_smoke_without_network_isolation_fails(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        dockerfile.write_text(
            dockerfile.read_text().replace(
                RUNTIME_SMOKE_RUN,
                "RUN bash /app/scripts/runtime_smoke_entrypoint.sh\n",
            ),
            encoding="utf-8",
        )
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("private netns", result.stderr)

    def test_dockerfile_agent_owned_scripts_fails(self):
        # run-79 EI-5: the controls must not live in agent-writable files.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        dockerfile.write_text(
            dockerfile.read_text().replace(
                "COPY scripts/ ./scripts/",
                "COPY --chown=opencode2:opencode2 scripts/ ./scripts/",
            ),
            encoding="utf-8",
        )
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("root-owned", result.stderr)

    def test_dockerfile_agent_owned_config_fails(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        dockerfile.write_text(
            dockerfile.read_text().replace(
                "COPY config/ ./config/",
                "COPY --chown=opencode2:opencode2 config/ ./config/",
            ),
            encoding="utf-8",
        )
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("root-owned", result.stderr)

    def test_dockerfile_without_readonly_chmod_fails(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        dockerfile.write_text(
            dockerfile.read_text().replace(
                "RUN chmod -R a-w /app/scripts /app/config", "RUN true"
            ),
            encoding="utf-8",
        )
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("read-only", result.stderr)

    def test_dockerfile_agent_owned_boot_files_fails(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for owner in ("opencode2:opencode2", "10003:10003"):
            for name in ("entrypoint.sh", "health_server.py", "agent_comm_protocol.json"):
                with self.subTest(owner=owner, name=name):
                    dockerfile.write_text(original + f"COPY --chown={owner} {name} ./\n")
                    result = self.run_parser(self.root)
                    self.assertEqual(result.returncode, 1)
                    self.assertIn("boot files must be root-owned", result.stderr)

    def test_dockerfile_writable_boot_file_fails(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for name in ("entrypoint.sh", "health_server.py", "agent_comm_protocol.json"):
            with self.subTest(name=name):
                dockerfile.write_text(original.replace(f" /app/{name}", ""))
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1)
                self.assertIn("read-only", result.stderr)

    def test_dockerfile_missing_filesystem_assertion_fails(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        dockerfile.write_text(dockerfile.read_text().replace(" --image-filesystem", ""))
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("verify installed policy-file ownership", result.stderr)

    def test_dockerfile_compile_out_run_commented_out_fails(self):
        # Run-90 FC-4 G1: a deleted/commented compile-out RUN must fail even
        # though the script stays named in COPY lines and comments.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for replacement in (
            "# RUN python3 /build/compile_out_remote_tunnel.py /build/opencode\n",
            "COPY scripts/compile_out_remote_tunnel.py /build/compile_out_remote_tunnel.py\n",
        ):
            with self.subTest(replacement=replacement.split(" ", 1)[0]):
                mutated = original.replace(
                    "RUN python3 /build/compile_out_remote_tunnel.py /build/opencode\n",
                    replacement,
                )
                # The name survives, so the old anywhere-grep would have passed.
                self.assertIn("compile_out_remote_tunnel.py", mutated)
                dockerfile.write_text(mutated, encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1)
                self.assertIn("lost the OpenTunnel compile-out RUN", result.stderr)
        dockerfile.write_text(original, encoding="utf-8")

    def test_dockerfile_binary_marker_scan_dropped_fails(self):
        # Run-90 FC-4 G5: dropping only the --binary scan used to pass because
        # the final --image-filesystem RUN still names exposure_policy_assert.py.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        marker = ("    && python3 /app/scripts/exposure_policy_assert.py "
                  "--lane /app --profile opencode2 "
                  "--binary /usr/local/lib/opencode2/opencode\n")
        self.assertIn(marker, original)
        dockerfile.write_text(
            original.replace(marker, marker.replace(
                " --binary /usr/local/lib/opencode2/opencode", "")),
            encoding="utf-8",
        )
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("binary marker scan", result.stderr)
        dockerfile.write_text(original, encoding="utf-8")

    def test_dockerfile_repermissioning_guarded_paths_fails(self):
        # Run-90 FC-4 G3b: no RUN may hand the guarded paths back to a
        # writable state after the final --image-filesystem assertion.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for line in (
            "RUN chown -R opencode2:opencode2 /app/scripts /app/config\n",
            "RUN chmod u+w /app/entrypoint.sh\n",
            "RUN chmod -R a-w /app/scripts && chmod u+w /app/config\n",
        ):
            with self.subTest(line=line):
                dockerfile.write_text(original + line, encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1)
                self.assertIn("re-permission", result.stderr)
        dockerfile.write_text(original, encoding="utf-8")

    def test_dockerfile_changes_after_filesystem_assertion_fail(self):
        # Run-96 FP-1: classify instructions, not shell command spellings.
        # All these changes would escape the already-executed image check.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for tail in (
            "COPY --chmod=0777 entrypoint.sh /app/entrypoint.sh\n",
            "COPY --chown=opencode2 entrypoint.sh /app/entrypoint.sh\n",
            "ADD --chown=opencode2 entrypoint.sh /app/entrypoint.sh\n",
            "copy --chmod=0777 entrypoint.sh /app/entrypoint.sh\n",
            "CoPy --chmod=0777 entrypoint.sh /app/entrypoint.sh\n",
            "COPY --chmod=0777 \\\n    entrypoint.sh /app/entrypoint.sh\n",
            'COPY ["entrypoint.sh", "/app/entrypoint.sh"]\n',
            "COPY --from=writable /app/entrypoint.sh /app/entrypoint.sh\n",
            'RUN ["chmod", "a+w", "/app/entrypoint.sh"]\n',
            "RUN /bin/chmod a+w /app/entrypoint.sh\n",
            "RUN install -o 10003 entrypoint.sh /app/entrypoint.sh\n",
            "RUN ln -sf /home/opencode2/entrypoint.sh /app/entrypoint.sh\n",
            "RUN cp -p /home/opencode2/entrypoint.sh /app/entrypoint.sh\n",
            "RUN setfacl -m u:10003:rw /app/entrypoint.sh\n",
            "WORKDIR /app\nRUN chmod a+w entrypoint.sh\n",
            "RUN chown -R opencode2 /app\n",
            "RUN chmod -R a+w /app//scripts\n",
            "RUN find /app -type f -exec chmod a+w {} +\n",
            'RUN path=/app/entrypoint.sh; chmod a+w "$path"\n',
            "RUN chmod +x /app/entrypoint.sh /app/health_server.py && chown -R opencode2 /app/scripts\n",
            'VOLUME ["/app"]\n',
            "ONBUILD RUN chmod a+w /app/entrypoint.sh\n",
            "ENV MUTABLE_PATH=/app\n",
            "ARG MUTABLE_PATH=/app\n",
            'SHELL ["/bin/sh", "-c"]\n',
            "FROM example.invalid/bun AS unchecked\n",
        ):
            with self.subTest(tail=tail):
                # A dead stage with agent-writable content for COPY --from.
                planted_stage = (
                    "FROM example.invalid/bun AS writable\nWORKDIR /app\n"
                    "COPY entrypoint.sh ./\nRUN chmod a+w entrypoint.sh\n"
                )
                dockerfile.write_text(planted_stage + original + tail, encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1)
                self.assertIn("after --image-filesystem", result.stderr)

    def test_dockerfile_metadata_after_filesystem_assertion_passes(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        dockerfile.write_text(
            dockerfile.read_text()
            + '\n# Mixed-case metadata and continued instructions are allowed.\n'
            + 'eXpOsE 8443\nhealthcheck --interval=30s \\\n    CMD curl -sf http://127.0.0.1:8443/health || exit 1\n'
            + 'user 10003:10003\nentrypoint ["/app/entrypoint.sh"]\n'
            + 'cmd ["--mode", "websocket"]\nLABEL policy="WI357"\nstopsignal SIGTERM\n',
            encoding="utf-8",
        )
        result = self.run_guard(self.root, without_git=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def assert_compile_out_failure(self, result):
        self.assertEqual(result.returncode, 1)
        if "worker exposure policy guard: ok" not in result.stdout:
            self.fail(
                "the guard's own tests failed before the Dockerfile check:\n"
                + result.stderr[-4000:]
            )
        self.assertIn("compile-out", result.stderr)

    def test_nested_guard_failure_has_a_concise_diagnostic(self):
        result = subprocess.CompletedProcess(
            ["guard"], 1, stdout="", stderr="x" * 5000 + "\nnested test failed",
        )
        with self.assertRaises(AssertionError) as caught:
            self.assert_compile_out_failure(result)
        message = str(caught.exception)
        self.assertIn("the guard's own tests failed before the Dockerfile check", message)
        self.assertIn("nested test failed", message)
        self.assertLess(len(message), 4100)

    def test_failing_lane_suite_is_named_before_the_dockerfile_checks(self):
        # WI#738: job 182901 reported only "must not override exposure-policy
        # variables" not found, burying the lane failure that never let the
        # Dockerfile checks run. The guard names the suite and run_guard puts
        # that name first.
        broken = self.root / "opencode2.4lunarwing" / "scripts" / "image_config_policy_test.py"
        broken.write_text(
            "import sys\nprint('deliberate lane failure')\nsys.exit(3)\n", encoding="utf-8"
        )
        result = self.run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertTrue(
            result.stderr.startswith("NESTED GUARD FAILURE (WI#738):"), result.stderr[:500]
        )
        self.assertIn(
            "opencode2.4lunarwing/scripts/image_config_policy_test.py", result.stderr
        )
        self.assertNotIn("worker exposure policy guard: ok", result.stdout)

    def test_nested_failure_diagnostic_is_silent_when_no_suite_failed(self):
        self.assertEqual(self.nested_failure_diagnostic(""), "")
        self.assertEqual(self.nested_failure_diagnostic("ok: fine\n"), "")

    def test_guard_timeout_names_the_nested_test_it_was_in(self):
        # WI#738: a hang inside the guard must not cost the name that the
        # nested -v run had already printed. No real hang here: a short real
        # limit would race the guard's start-up on a loaded runner.
        expired = subprocess.TimeoutExpired(
            ["bash", "guard"], 120,
            output=b"x" * 5000 + b"\nprinted by a nested test\n",
            stderr=b"y" * 5000 + b"\ntest_planted_hang (planted.Case.test_planted_hang) ... ",
        )
        with mock.patch.object(subprocess, "run", side_effect=expired):
            with self.assertRaises(AssertionError) as caught:
                self.run_guard(self.root)
        message = str(caught.exception)
        self.assertIn("still running after 120 seconds", message)
        self.assertIn("printed by a nested test", message)
        self.assertTrue(
            message.endswith("test_planted_hang (planted.Case.test_planted_hang) ... "),
            message[-200:],
        )
        self.assertLess(len(message), 4300)

    def test_dockerfile_compile_out_must_precede_builder_build(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        without_patch = original.replace(COMPILE_OUT_RUN, "")
        for name, mutated in {
            "after-build": without_patch.replace(BUILD_RUN, BUILD_RUN + COMPILE_OUT_RUN),
            "unused-stage": (
                "FROM example.invalid/bun AS unused\n"
                + COMPILE_OUT_COPY + COMPILE_OUT_RUN + without_patch
            ),
            "runtime-stage": without_patch.replace(READONLY_RUN, COMPILE_OUT_RUN + READONLY_RUN),
            "missing-build": original.replace(BUILD_RUN, ""),
        }.items():
            with self.subTest(name=name):
                dockerfile.write_text(mutated, encoding="utf-8")
                result = self.run_guard(self.root)
                self.assert_compile_out_failure(result)

    def test_dockerfile_builder_build_must_be_headless(self):
        # WI#1331: the pinned v2.7.0 CLI build needs a Rune Web bundle unless
        # upstream is told to skip it, so the --single-only command has to fail
        # the parser with the headless diagnostic rather than reach the
        # protected candidate build. The reordered flags keep --single too.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        self.assertIn(BUILD_RUN, original)
        for name, build in {
            "web-ui": WEB_UI_BUILD_RUN,
            "reordered": BUILD_RUN.replace("--single --skip-web-ui", "--skip-web-ui --single"),
            "extra-flag": BUILD_RUN.rstrip("\n") + " --baseline\n",
        }.items():
            with self.subTest(name=name):
                dockerfile.write_text(original.replace(BUILD_RUN, build), encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1)
                self.assertIn("must build the OpenCode CLI headless", result.stderr)

    def test_dockerfile_compile_out_requires_exact_source_copy(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for name, mutated in {
            "commented-copy": original.replace(COMPILE_OUT_COPY, "# " + COMPILE_OUT_COPY),
            "wrong-source": original.replace("COPY scripts/compile_out_remote_tunnel.py", "COPY other.py"),
            "dot-is-literal": original.replace("COPY scripts/compile_out_remote_tunnel.py", "COPY scripts/compile_out_remote_tunnelXpy"),
            "copy-after-run": original.replace(COMPILE_OUT_COPY + COMPILE_OUT_RUN, COMPILE_OUT_RUN + COMPILE_OUT_COPY),
        }.items():
            with self.subTest(name=name):
                dockerfile.write_text(mutated, encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1)
                self.assertIn("compile-out", result.stderr)

    def test_dockerfile_binary_scan_cannot_mask_failure(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        marker = "--binary /usr/local/lib/opencode2/opencode\n"
        for suffix in (" || true", " ; true", " \\\n    || true"):
            with self.subTest(suffix=suffix):
                dockerfile.write_text(original.replace(marker, marker.rstrip() + suffix + "\n"))
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1)
                self.assertIn("binary marker scan", result.stderr)

    def test_dockerfile_readonly_step_must_be_exact(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        exec_prefix = "RUN chmod +x /app/entrypoint.sh /app/health_server.py && "
        for replacement in (
            READONLY_RUN.rstrip() + " && chown -R opencode2 /app/scripts\n",
            exec_prefix + "chown -R opencode2 /app/scripts\n",
            exec_prefix + READONLY_RUN.removeprefix("RUN ").rstrip() + " && chmod u+w /app/config\n",
            READONLY_RUN.replace("entrypoint.sh", "entrypointXsh"),
        ):
            with self.subTest(replacement=replacement):
                dockerfile.write_text(original.replace(READONLY_RUN, replacement), encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1)
                self.assertIn("read-only", result.stderr)

    def test_dockerfile_binary_scan_must_share_the_assert_stage(self):
        # Run-97 FQ-1: BuildKit and buildah skip unused stages, so the exact
        # wrapper-install + marker-scan line in a dead (or wrong) stage
        # satisfies the presence check while the shipped image has neither
        # the wrapper (control 2) nor the marker scan (control 5). The runtime
        # stage then restores a plain binary at the wrapper path.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        self.assertIn(BINARY_SCAN_RUN, original)
        replaced = original.replace(
            BINARY_SCAN_RUN,
            "RUN cp /usr/local/lib/opencode2/opencode /usr/local/bin/opencode\n",
        )
        for name, mutated in {
            "dead-stage": "FROM example.invalid/bun AS deadscan\n" + BINARY_SCAN_RUN + replaced,
            "builder-stage": replaced.replace(
                "FROM example.invalid/bun AS builder\n",
                "FROM example.invalid/bun AS builder\n" + BINARY_SCAN_RUN,
            ),
        }.items():
            with self.subTest(name=name):
                dockerfile.write_text(mutated, encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("same stage", result.stderr)
        dockerfile.write_text(original, encoding="utf-8")

    def test_dockerfile_last_user_must_be_agent_uid(self):
        # Run-97 FQ-2: a USER root tail (or a missing group) would void the
        # root-owned read-only controls outside mt-admin-managed deployments.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for name, mutated in {
            "root-user": original + "USER root\n",
            "numeric-root": original + "USER 0:0\n",
            "no-group": original.replace("USER 10003:10003", "USER 10003"),
        }.items():
            with self.subTest(name=name):
                dockerfile.write_text(mutated, encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("last USER", result.stderr)
        dockerfile.write_text(original, encoding="utf-8")

    def test_dockerfile_parser_directive_comments_fail(self):
        # Run-97 FQ-3: with escape=` Docker treats a trailing backslash as a
        # literal, so a LABEL line ending in "\" followed by RUN after the
        # final assertion passes the guard's continuation joining while Docker
        # executes the RUN. Refuse the directives instead of emulating the
        # parser grammar. Run-103 GD-1: the refusal must also cover the
        # grammar's whitespace-around-'=' spellings and a UTF-8 BOM prefix
        # (Docker strips the BOM before parsing, so both hide a directive the
        # old regex never matched).
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        tail = "LABEL hidden=yes \\\nRUN chown -R opencode2:opencode2 /app\n"
        for directive in (
            "# escape=`\n",
            "# SyNtAx=docker/dockerfile:1\n",
            "  # check=true\n",
            "# escape = `\n",
            "\ufeff# escape=`\n",
        ):
            with self.subTest(directive=directive.strip()):
                dockerfile.write_text(directive + original + tail, encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("parser directive", result.stderr)
        # Run-106 GJ-1: BuildKit trims leading Unicode whitespace (Go
        # unicode.IsSpace) before directive detection, but the guard's
        # [[:space:]] trim is ASCII-only — the directive behind such a
        # character is invisible here while the builder honours it. The
        # guard now refuses any non-empty line whose first byte is not
        # printable ASCII.
        for prefix in ("\u00a0", "\u0085", "\u202f"):
            with self.subTest(unicode_prefix=hex(ord(prefix))):
                dockerfile.write_text(
                    prefix + "# escape=`\n" + original + tail, encoding="utf-8"
                )
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("printable ASCII", result.stderr)
        dockerfile.write_text(original, encoding="utf-8")

    def test_dockerfile_escaped_trailing_backslash_fails(self):
        # Run-106 GJ-2: BuildKit does not continue a line ending in two
        # backslashes (an escaped escape token), but the guard joined any
        # backslash-final line — so `LABEL hidden=yes \\` followed by a
        # post-assert root RUN looked like one harmless LABEL here while
        # BuildKit executed the RUN (buildah/podman joins the line, so the
        # guard matched local podman builds but not the CI builder).
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for name, tail in {
            "two-backslashes": "LABEL hidden=yes \\\\\nRUN chown -R opencode2:opencode2 /app\n",
            "trailing-space": "LABEL hidden=yes \\\\ \nRUN chown -R opencode2:opencode2 /app\n",
        }.items():
            with self.subTest(name=name):
                dockerfile.write_text(
                    original.replace(FILESYSTEM_ASSERTION, FILESYSTEM_ASSERTION + tail),
                    encoding="utf-8",
                )
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("escaped backslash", result.stderr)
        dockerfile.write_text(original, encoding="utf-8")

    def test_dockerfile_whitespace_after_continuation_fails(self):
        # GW-2: BuildKit joins backslash + space/tab/CRLF, swallowing the
        # required assert RUN into the preceding instruction. The old guard
        # counted the physical RUN anyway, so this was a false pass.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for prefix in (
            "ENV LUNARWING_STAGE=final \\\u0020\n",
            "ENV LUNARWING_STAGE=final \\\r\n",
            "RUN echo prepared \\\t\n",
        ):
            with self.subTest(prefix=prefix):
                dockerfile.write_text(original.replace(
                    FILESYSTEM_ASSERTION, prefix + FILESYSTEM_ASSERTION
                ), encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("continuation backslash must not have trailing whitespace", result.stderr)

    def test_dockerfile_late_bom_and_nul_bytes_fail(self):
        # Run-110 GX-1: BuildKit strips a BOM before the first line only and
        # keeps NUL bytes, while bash's read drops them. Either spelling ended
        # a LABEL for BuildKit while the guard joined the next RUN into it.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_bytes()
        assertion = FILESYSTEM_ASSERTION.encode()
        hidden = b"RUN cp /usr/local/lib/opencode2/opencode /usr/local/bin/opencode\n"
        for name, inserted, reason in (
            ("bom-line", b"LABEL poc=1\\\n\xef\xbb\xbf\n", "does not start with printable ASCII"),
            ("bom-comment", b"LABEL poc=1 \\\n\xef\xbb\xbf#=hidden\n", "does not start with printable ASCII"),
            ("nul-after-backslash", b"LABEL poc=1\\\x00\n", "NUL bytes"),
            ("nul-comment", b"LABEL poc=1 \\\n\x00#=hidden\n", "NUL bytes"),
        ):
            with self.subTest(name=name):
                dockerfile.write_bytes(original.replace(assertion, assertion + inserted + hidden, 1))
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(reason, result.stderr)
        dockerfile.write_bytes(original)

    def test_missing_dockerfile_names_the_real_cause(self):
        # WI#425 GZ-2: a missing or unreadable Dockerfile used to surface as
        # the misleading "contains NUL bytes" failure (the inline probe's
        # open() raises before any byte is inspected; the `if !` branch then
        # printed the NUL text). It failed closed; the message must now name
        # the real cause. Mutation pin: removing the readability guard
        # reverts the message to "NUL bytes".
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_bytes()
        dockerfile.unlink()
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("missing or unreadable", result.stderr)
        self.assertNotIn("NUL bytes", result.stderr)
        dockerfile.write_bytes(original)
        # Run-111 GZ-1: BuildKit keeps the character before a continuation
        # backslash and appends the next line with no separator, while the
        # guard joins with a space. `SHEL\` + `L [...]` therefore reached the
        # guard as the word SHEL (never matching the SHELL refusal) and
        # `ARG LUNARWING_WRAPPER_\` + `SHA256=…` hid a protected name from
        # the literal checks, while BuildKit parsed each pair as one
        # instruction; a lone backslash before SHELL behaves the same way.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for snippet in (
            'SHEL\\\nL ["/bin/sh", "-c"]\n',
            '\\\nSHELL ["/bin/sh", "-c"]\n',
            'ARG LUNARWING_WRAPPER_\\\nSHA256=evil\n',
        ):
            with self.subTest(snippet=snippet):
                dockerfile.write_text(original.replace(
                    FILESYSTEM_ASSERTION, snippet + FILESYSTEM_ASSERTION
                ), encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(
                    "continuation backslash must be preceded by whitespace", result.stderr
                )
        # Control: whitespace before the backslash is a legitimate multi-line
        # instruction and must keep passing.
        dockerfile.write_text(original.replace(
            WRAPPER_ANCHOR_ARG,
            "RUN echo one \\\n && echo two \\\n && echo three\n" + WRAPPER_ANCHOR_ARG,
        ), encoding="utf-8")
        result = self.run_parser(self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        dockerfile.write_text(original, encoding="utf-8")

    def test_dockerfile_continuation_glue_matches_buildkits_space_or_tab(self):
        # Run-112 HD-1: GZ-1's acceptance class was bash's locale-dependent
        # [[:space:]] — wider than BuildKit's space-or-tab even in the C
        # locale (VT, FF, CR are folded into the join while BuildKit keeps
        # the byte) and wider again under C.UTF-8 (U+3000 et al. accepted as
        # glue). VT/FF/CR anywhere in a line are now refused outright, and
        # the glue test accepts spaces and tabs only, so the U+3000 spelling
        # is refused under every locale with the GZ-1 message.
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_bytes()
        assertion = FILESYSTEM_ASSERTION.encode()
        for name, payload, reason in (
            ("vt-glue", b"RUN echo a\x0b\\\nb\n",
             "vertical tab, form feed or carriage return byte (run-112 HD-1)"),
            ("ff-glue", b"RUN echo a\x0c\\\nb\n",
             "vertical tab, form feed or carriage return byte (run-112 HD-1)"),
            ("cr-glue", b"RUN echo a\x0d\\\nb\n",
             "vertical tab, form feed or carriage return byte (run-112 HD-1)"),
            ("u3000-glue", "LABEL probe=a\u3000\\\nb=c\n".encode(),
             "continuation backslash must be preceded by whitespace"),
        ):
            with self.subTest(name=name):
                dockerfile.write_bytes(original.replace(
                    assertion, payload + assertion, 1
                ))
                result = self.run_parser(
                    self.root,
                    # The official python CI images set LANG=C.UTF-8, so the
                    # U+3000 class gap only reproduced under that locale.
                    env_extra={"LC_ALL": "C.UTF-8"},
                )
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(reason, result.stderr)
        dockerfile.write_bytes(original)

    def test_dockerfile_heredocs_cannot_swallow_assertion(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for prefix, terminator in (
            ("RUN cat >/dev/null <<LABEL\n", "LABEL\n"),
            ("RUN cat >/dev/null <<USER\n", "USER\n"),
            ("RUN cat >/dev/null <<-'LABEL'\n", "LABEL\n"),
            ("COPY <<LABEL /ignored\n", "LABEL\n"),
            ("ADD <<LABEL /ignored\n", "LABEL\n"),
            ("RUN cat >/dev/null <\\\n<LABEL\n", "LABEL\n"),
        ):
            with self.subTest(prefix=prefix):
                dockerfile.write_text(original.replace(
                    FILESYSTEM_ASSERTION, prefix + FILESYSTEM_ASSERTION + terminator
                ), encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("heredocs are not allowed", result.stderr)

    def test_dockerfile_shell_override_fails(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for shell in (
            'SHELL ["/bin/sh", "-c"]\n',
            'sHeLl ["/usr/bin/env", "-u", "LUNARWING_REAL_OPENCODE", "/bin/sh", "-c"]\n',
        ):
            with self.subTest(shell=shell):
                dockerfile.write_text(original.replace(
                    FILESYSTEM_ASSERTION, shell + FILESYSTEM_ASSERTION
                ), encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("SHELL overrides are not allowed", result.stderr)

    def test_dockerfile_policy_variable_overrides_fail(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for name, value in (
            ("LUNARWING_WRAPPER_SHA256", "0" * 64),
            ("LUNARWING_REAL_OPENCODE", "/tmp/other-opencode"),
            ("OPENCODE_BIN", "/usr/local/lib/opencode2/opencode"),
        ):
            for prefix in ("ENV", "ARG", "RUN export"):
                with self.subTest(name=name, prefix=prefix):
                    dockerfile.write_text(original.replace(
                        FILESYSTEM_ASSERTION,
                        f"{prefix} {name}={value}\n" + FILESYSTEM_ASSERTION,
                    ), encoding="utf-8")
                    result = self.run_parser(self.root)
                    self.assertEqual(result.returncode, 1, result.stdout)
                    self.assertIn("must not override exposure-policy variables", result.stderr)

    def test_dockerfile_expanded_and_legacy_env_keys_fail(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        for env in (
            "ARG P=LUNARWING_WRAPPER_\nENV ${P}SHA256=tampered\n",
            "ARG P=LUNARWING_REAL_\nENV SAFE=value ${P}OPENCODE=/tmp/other\n",
            "ARG P=OPENCODE_\nENV ${P}BIN=/tmp/other\n",
            'ARG P=OPENCODE_\nENV "${P}BIN"=/tmp/other\n',
            'ENV OPENCODE_"BIN"=/tmp/other\n',
            "ENV STAGE final\n",
            "ENV STAGE final=other\n",
        ):
            with self.subTest(env=env):
                dockerfile.write_text(original.replace(
                    FILESYSTEM_ASSERTION, env + FILESYSTEM_ASSERTION
                ), encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("ENV requires literal, unprotected key=value assignments", result.stderr)

    def test_dockerfile_literal_env_keys_allow_expanded_and_quoted_values(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        dockerfile.write_text(dockerfile.read_text().replace(
            WRAPPER_ANCHOR_ARG,
            'ENV PATH=/opt/bin:$PATH NOTE="two words" OTHER="${BASE:-default}"\n'
            + WRAPPER_ANCHOR_ARG,
        ), encoding="utf-8")
        result = self.run_guard(self.root, without_git=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_dockerfile_wrapper_anchor_arg_must_be_in_assertion_stage(self):
        dockerfile = self.root / "opencode2.4lunarwing" / "Dockerfile"
        original = dockerfile.read_text()
        without_anchor = original.replace(WRAPPER_ANCHOR_ARG, "")
        for name, mutated in {
            "missing": without_anchor,
            "commented": original.replace(WRAPPER_ANCHOR_ARG, "# " + WRAPPER_ANCHOR_ARG),
            "global": WRAPPER_ANCHOR_ARG + without_anchor,
            "builder-only": without_anchor.replace(COMPILE_OUT_COPY, WRAPPER_ANCHOR_ARG + COMPILE_OUT_COPY),
        }.items():
            with self.subTest(name=name):
                dockerfile.write_text(mutated, encoding="utf-8")
                result = self.run_parser(self.root)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("must declare ARG LUNARWING_WRAPPER_SHA256=", result.stderr)

    def test_executor_missing_deny_fails(self):
        executor = self.root / "opencode2.4lunarwing" / "scripts" / "opencode_task_executor.ts"
        executor.write_text(
            EXECUTOR_RULESET.replace(
                '    { action: "shell", resource: "*opencode pair *", effect: "deny" },\n', ""
            ),
            encoding="utf-8",
        )
        result = self.run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("lost the shell deny for 'opencode pair'", result.stderr)

    def test_executor_deny_before_allow_fails(self):
        executor = self.root / "opencode2.4lunarwing" / "scripts" / "opencode_task_executor.ts"
        lines = EXECUTOR_RULESET.splitlines(keepends=True)
        allow = next(line for line in lines if '"shell", resource: "*"' in line)
        denies = [line for line in lines if "opencode" in line and "deny" in line]
        reordered = "\n".join(denies + [allow]) + "\n"
        executor.write_text(reordered, encoding="utf-8")
        result = self.run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("ordering regressed", result.stderr)


class GuardFixtureCoverageTests(unittest.TestCase):
    """WI#1131: the guard and its fixture list lanes independently.

    Registering a lane in ``check-worker-exposure-policy.sh`` without adding
    the matching ``shutil.copytree`` to the fixture below makes the guard run
    against a root with no such lane, and the WI#738 nested-guard path turns
    one missing file into a red ``ci-config``. That defect shipped twice:
    !3189 (kimi, AYG-1) and !3198 (pebble, AYO-1). Both were found by
    reproducing the fixture, not by any gate. These checks are that gate, and
    they need no fixture tree, so they run in the author's own unittest pass.
    """

    @staticmethod
    def declared_lanes(guard_text: str) -> set[str]:
        # The lanes the guard can reach are its `$repo_root/<lane>` variable
        # assignments, not the free-text run_nested labels (opencode4 is driven
        # through the opencode2 assert with `--profile opencode-v1`).
        body = "\n".join(
            line for line in guard_text.splitlines() if not line.lstrip().startswith("#")
        )
        return set(re.findall(r'(?m)^\w*lane="\$repo_root/([\w.]+)"$', body))

    @staticmethod
    def copied_lanes(fixture_text: str) -> set[str]:
        body = "\n".join(
            line for line in fixture_text.splitlines() if not line.lstrip().startswith("#")
        )
        return set(re.findall(r'ROOT / "([\w.]+)"', body))

    def test_every_lane_the_guard_drives_travels_with_the_fixture(self):
        missing = sorted(
            self.declared_lanes(SCRIPT.read_text(encoding="utf-8"))
            - self.copied_lanes(pathlib.Path(__file__).read_text(encoding="utf-8"))
        )
        self.assertEqual(
            missing,
            [],
            "check-worker-exposure-policy.sh drives lanes the fixture never "
            "copies; add a shutil.copytree for each (WI#1131): " + ", ".join(missing),
        )

    def test_a_registered_but_uncopied_lane_is_caught(self):
        # Negative control: the gate must go red on the AYG-1/AYO-1 shape, not
        # only stay green on the current tree.
        guard = SCRIPT.read_text(encoding="utf-8").replace(
            'kimi_lane="$repo_root/kimicode4lunarwing"',
            'kimi_lane="$repo_root/kimicode4lunarwing"\n'
            'ghost_lane="$repo_root/ghost4lunarwing"',
        )
        fixture = pathlib.Path(__file__).read_text(encoding="utf-8")
        self.assertEqual(
            sorted(self.declared_lanes(guard) - self.copied_lanes(fixture)),
            ["ghost4lunarwing"],
        )


class GuardDirectParserCoverageTests(unittest.TestCase):
    """WI#1183: the direct parser path must stay a Dockerfile-only fast path.

    ``run_guard`` keeps the shell-then-parser integration and every
    non-Dockerfile surface; ``run_parser`` may only be used where the shell
    guard would run the same nested lane suites against an unchanged lane and
    reach the same parser verdict. These checks are that gate, and they need no
    fixture tree, so they run in the author's own unittest pass.
    """

    PATH = pathlib.Path(__file__)
    # This class's own methods name run_parser as data; they are not cases.
    OWN_GATE_METHODS = frozenset({
        "method_bodies",
        "direct_parser_methods",
        "non_dockerfile_writes",
        "test_direct_parser_cases_only_mutate_the_dockerfile",
        "test_direct_parser_cases_use_no_no_git_path",
        "test_a_non_dockerfile_mutation_is_caught",
        "test_every_shell_before_parser_integration_stays_on_the_guard",
        "test_the_gate_ignores_only_its_own_methods",
        "test_the_retained_dockerfile_corpus_still_rejects_a_broken_dockerfile",
        "test_the_retained_source_case_still_rejects_a_broken_non_dockerfile",
    })

    @classmethod
    def method_bodies(cls) -> dict[str, str]:
        text = cls.PATH.read_text(encoding="utf-8")
        bodies: dict[str, str] = {}
        current = None
        for line in text.splitlines(keepends=True):
            match = re.match(r"^    def (\w+)\(", line)
            if match:
                # Skip this class's own gate methods: they mention run_parser
                # as data, not as a case under test.
                current = match.group(1)
                bodies[current] = ""
            elif re.match(r"^\S", line):
                current = None
            if current is not None:
                bodies[current] += line
        for name in cls.OWN_GATE_METHODS:
            bodies.pop(name, None)
        return bodies

    def test_the_gate_ignores_only_its_own_methods(self):
        # A typo in OWN_GATE_METHODS would silently stop the boundary gate from
        # seeing the cases it is meant to police.
        defined = {
            match.group(1)
            for match in re.finditer(
                r"^    def (\w+)\(", self.PATH.read_text(encoding="utf-8"), re.M
            )
        }
        self.assertEqual(self.OWN_GATE_METHODS - defined, set())

    @classmethod
    def direct_parser_methods(cls) -> set[str]:
        return {
            name
            for name, body in cls.method_bodies().items()
            if "self.run_parser(" in body
        }

    def test_the_retained_dockerfile_corpus_still_rejects_a_broken_dockerfile(self):
        # Acceptance control: a run_parser case that stops rejecting a broken
        # Dockerfile for the intended reason must go red here.
        self.assertIn("self.run_parser(self.root)", self.method_bodies()[
            "test_dockerfile_without_compile_out_fails"
        ])
        self.assertIn("self.assertIn(\"compile-out\"", self.method_bodies()[
            "test_dockerfile_without_compile_out_fails"
        ])

    def test_the_retained_source_case_still_rejects_a_broken_non_dockerfile(self):
        # Acceptance control: the non-Dockerfile fixture case stays on the
        # combined guard and keeps its own refusal reason.
        body = self.method_bodies()["test_missing_share_pin_fails"]
        self.assertIn("self.run_guard(self.root)", body)
        self.assertIn('must pin "share": "disabled"', body)

    @staticmethod
    def non_dockerfile_writes(body: str) -> list[str]:
        return sorted(
            target
            for target in re.findall(
                r"^        (\w+)\.(?:write_text|write_bytes|unlink)\(", body, re.M
            )
            if target != "dockerfile"
        )

    def test_direct_parser_cases_only_mutate_the_dockerfile(self):
        offenders = {
            name: self.non_dockerfile_writes(body)
            for name, body in self.method_bodies().items()
            if "self.run_parser(" in body and self.non_dockerfile_writes(body)
        }
        self.assertEqual(
            offenders,
            {},
            "a run_parser case mutates something other than the lane Dockerfile, "
            "so the shell guard's own checks could change its verdict: "
            + repr(sorted(offenders)),
        )

    def test_direct_parser_cases_use_no_no_git_path(self):
        offenders = sorted(
            name
            for name, body in self.method_bodies().items()
            if "self.run_parser(" in body and "without_git" in body
        )
        self.assertEqual(
            offenders,
            [],
            "the no-Git lane needs the guard's own repo-root resolution: "
            + repr(offenders),
        )

    def test_a_non_dockerfile_mutation_is_caught(self):
        # Negative control: the gate must go red on a case that breaks a
        # non-Dockerfile surface, not only stay green on the current tree.
        planted = (
            "    def test_dockerfile_planted_offender(self):\n"
            "        config = self.root / \"opencode2.4lunarwing\" / \"config\"\n"
            "        config.write_text(\"{}\")\n"
            "        result = self.run_parser(self.root)\n"
        )
        self.assertEqual(self.non_dockerfile_writes(planted), ["config"])

    def test_every_shell_before_parser_integration_stays_on_the_guard(self):
        # The two no-Git positives, the compile-out ordering case that asserts
        # shell success, the fixture controls, the real tree and the source and
        # executor mutations must keep paying for the whole guard.
        required = {
            # Shell-before-parser, nested-failure and timeout diagnostics.
            "test_nested_guard_failure_has_a_concise_diagnostic",
            "test_nested_failure_diagnostic_is_silent_when_no_suite_failed",
            "test_real_tree_passes",
            "test_real_tree_passes_without_git",
            "test_fixture_passes",
            "test_fixture_passes_without_git",
            "test_missing_share_pin_fails",
            "test_dockerfile_metadata_after_filesystem_assertion_passes",
            "test_dockerfile_literal_env_keys_allow_expanded_and_quoted_values",
            "test_dockerfile_compile_out_must_precede_builder_build",
            "test_failing_lane_suite_is_named_before_the_dockerfile_checks",
            "test_guard_timeout_names_the_nested_test_it_was_in",
            "test_executor_missing_deny_fails",
            "test_executor_deny_before_allow_fails",
        }
        bodies = self.method_bodies()
        self.assertEqual(required - set(bodies), set())
        self.assertEqual(
            sorted(required & self.direct_parser_methods()),
            [],
            "an integration case was moved onto the direct parser path",
        )


if __name__ == "__main__":
    unittest.main()
