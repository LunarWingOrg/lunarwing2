#!/usr/bin/env python3
"""Exercise the CI wrapper digest contract without building/publishing images."""

import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / ".gitlab/scripts/build-worker-image.sh"
# BuildKit lines from job 204104 (pipeline 8578, trace lines 1092–1096),
# with GitLab's timestamps/stream prefixes removed as in the wrapper's log.
JOB_204104_TRACE = pathlib.Path(__file__).with_name("fixtures") / "job-204104-buildkit.log"


class WorkerBuildArgsTests(unittest.TestCase):
    def setUp(self):
        # PATH shims need an exec-capable filesystem (some hosts mount /tmp noexec).
        temporary = tempfile.TemporaryDirectory(dir=ROOT)
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        # Keep the PATH closed so this cannot contact a real builder or
        # registry even if the production script changes.
        for name in (
            "sh", "sha256sum", "cut", "tr", "base64", "mkdir", "awk", "grep", "tee", "rm",
            "sed", "cat",
        ):
            tool = shutil.which(name)
            self.assertIsNotNone(tool, f"required tool {name!r} not found")
            (self.bin / name).symlink_to(tool)
        # The retry backoff must not slow the hermetic suite. Record each
        # requested delay so the backoff curve and its ceiling stay pinned.
        self.sleeps = self.root / "sleeps.txt"
        self.write_shim(
            "sleep",
            f"#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{self.sleeps}'\nexit 0\n",
        )
        self.log = self.root / "build-calls.jsonl"
        self.script = self.root / SCRIPT.name
        shutil.copy(SCRIPT, self.script)
        shutil.copytree(
            ROOT / "opencode2.4lunarwing", self.root / "opencode2.4lunarwing",
            ignore=shutil.ignore_patterns("node_modules", "__pycache__"),
        )
        self.wrapper = self.root / "opencode2.4lunarwing/scripts/opencode-exposure-guard.sh"
        self.write_shim("git", "#!/bin/sh\nprintf '%s\\n' 1700000000\n")
        # WI#1235: a hermetic registry stand-in for the post-push digest
        # verification. It answers from files, never the network: the token
        # request writes REGISTRY_TOKEN_FILE to stdout, the manifest request
        # writes REGISTRY_MANIFEST_FILE to its -O target and the configured
        # headers to stderr, mirroring wget -S. Any URL it does not recognize
        # is a refusal, so an unexpected registry call fails closed. The token
        # and manifest files do not exist by default, which keeps every
        # existing fixture hermetic — the verification then finds no token and
        # fails closed without changing their behavior.
        self.wget_calls = self.root / "wget-calls.txt"
        self.write_shim(
            "wget",
            "#!/bin/sh\n"
            "output=\n"
            "url=\n"
            "headers=\n"
            "while [ \"$#\" -gt 0 ]; do\n"
            "    case \"$1\" in\n"
            "        -O) output=$2; shift 2 ;;\n"
            "        -T) shift 2 ;;\n"
            "        -S) shift ;;\n"
            "        --header) shift 2 ;;\n"
            "        -q) shift ;;\n"
            "        http*) url=$1; shift ;;\n"
            "        *) shift ;;\n"
            "    esac\n"
            "done\n"
            f"printf '%s\\n' \"$url\" >> '{self.wget_calls}'\n"
            "case \"$url\" in\n"
            "    */jwt/auth*)\n"
            "        [ -f \"$REGISTRY_TOKEN_FILE\" ] && cat \"$REGISTRY_TOKEN_FILE\"\n"
            "        ;;\n"
            "    */manifests/*)\n"
            "        [ -n \"$REGISTRY_HEADERS\" ] && printf '%s\\n' \"$REGISTRY_HEADERS\" >&2\n"
            "        [ -f \"$REGISTRY_MANIFEST_FILE\" ] || exit 1\n"
            "        if [ -n \"$output\" ]; then\n"
            "            cat \"$REGISTRY_MANIFEST_FILE\" >\"$output\"\n"
            "        else\n"
            "            cat \"$REGISTRY_MANIFEST_FILE\"\n"
            "        fi\n"
            "        ;;\n"
            "    *) exit 1 ;;\n"
            "esac\n",
        )
        # BUILDCTL_MODE steers failure injection without contacting a builder
        # or registry. Each failure mode emits the job-trace signature that the
        # production retry classifier must accept or reject.
        self.write_shim("buildctl-daemonless.sh", f"""#!{sys.executable}
import json
import os
import pathlib
import sys
args = sys.argv[1:]
with open(os.environ["BUILD_CALLS"], "a") as log:
    log.write(json.dumps(args) + "\\n")
state = pathlib.Path(os.environ["BUILDCTL_STATE"])
count = int(state.read_text().strip()) + 1 if state.exists() else 1
state.write_text(str(count))
# WI#1235: the production loop truncates the metadata file before every
# attempt, so record what buildctl found on entry.
metadata_argument = args[args.index("--metadata-file") + 1]
with open(os.environ["METADATA_STATES"], "a") as states:
    states.write("%d %s\\n" % (count, "populated" if os.path.exists(metadata_argument) and os.path.getsize(metadata_argument) else "empty"))
mode = os.environ.get("BUILDCTL_MODE", "ok")
if mode == "fail_always" or (mode == "fail_once" and count == 1):
    print("#33 [auth] registry.invalid/example/worker/worker-opencode2:pull,push token for registry.invalid", file=sys.stderr)
    print("ERROR: failed to push registry.invalid/example/worker/worker-opencode2:tag: failed to authorize: failed to fetch oauth token: unexpected status from POST request to https://git.lunarwing.invalid/jwt/auth: 429 Too Many Requests: Retry later", file=sys.stderr)
    sys.exit(1)
if mode == "fail_push_trace_once" and count == 1:
    print(os.environ["PUSH_TRACE_LINE"], file=sys.stderr)
    sys.exit(1)
if mode == "fail_snapshot_always" or (mode == "fail_snapshot_once" and count == 1):
    print("#12 [builder 3/13] RUN apt-get update && apt-get install", file=sys.stderr)
    print("E: Failed to fetch https://snapshot.debian.org/archive/debian/20261024T011300Z/pool/example.deb  504  Gateway Timeout", file=sys.stderr)
    sys.exit(1)
if mode == "fail_snapshot_killed_once" and count == 1:
    print("#12 [runtime 2/17] RUN apt-get update", file=sys.stderr)
    print("Killed", file=sys.stderr)
    # Real-trace shape from pipeline 7174, job 156769: BuildKit prints the
    # whole RUN command and escapes its inner double quotes as \".
    print('error: failed to solve: process "/bin/sh -c set -eu;     rm -f /etc/apt/sources.list.d/debian.sources;     printf \\'%s\\\\n\\'       \\\\"deb http://snapshot.debian.org/archive/debian/${{DEBIAN_SNAPSHOT}}/ trixie main\\\\"       > /etc/apt/sources.list;     timeout 240 apt-get update" did not complete successfully: exit code: 137', file=sys.stderr)
    sys.exit(1)
if mode == "fail_snapshot_timeout_once" and count == 1:
    print('ERROR: failed to solve: process "/bin/sh -c timeout 1200 apt-get install from snapshot.debian.org" did not complete successfully: exit code: 124', file=sys.stderr)
    sys.exit(1)
if mode == "fail_compile_killed_after_snapshot_header":
    print('#7 [runtime 2/18] RUN set -eu; printf "deb http://snapshot.debian.org/archive/debian/..."', file=sys.stderr)
    print('ERROR: failed to solve: process "/bin/sh -c bun build --compile ..." did not complete successfully: exit code: 137', file=sys.stderr)
    sys.exit(1)
if mode == "fail_compile_after_snapshot_delay_warning":
    print("#12 [builder 3/13] RUN apt-get update", file=sys.stderr)
    print("W: Tried to start delayed item http://snapshot.debian.org/archive/debian/20261024T011300Z but failed", file=sys.stderr)
    print('ERROR: failed to solve: process "/bin/sh -c make" did not complete successfully: exit code: 2', file=sys.stderr)
    sys.exit(1)
if mode == "fail_download" and os.environ["DOWNLOAD_FAIL_CALL"] in ("all", str(count)):
    sys.stderr.write(os.environ["DOWNLOAD_TRACE"])
    sys.exit(1)
if mode == "fail_compile":
    print("ERROR: failed to solve: process \\"/bin/sh -c make\\" did not complete successfully: exit code: 2", file=sys.stderr)
    sys.exit(1)
# WI#1235: the pipeline 10257 job 270185 shape. The push finished and the
# daemonless wrapper lost its rootless buildkitd eight seconds later; whether
# buildctl had already flushed the metadata file is the shim's switch.
if mode in ("post_push_socket_loss", "post_push_socket_loss_no_metadata") and count == 1:
    print("#44 exporting to image", file=sys.stderr)
    print("#44 pushing layers 3.2s done", file=sys.stderr)
    print("#44 pushing manifest for registry.invalid/example/worker/worker-opencode2:tag@sha256:" + "0" * 64 + " 1.3s done", file=sys.stderr)
    print("#44 DONE 41.4s", file=sys.stderr)
    print("could not connect to unix:///run/user/1000/buildkit/buildkitd.sock after 10 trials", file=sys.stderr)
    print("========== log ==========", file=sys.stderr)
    if mode == "post_push_socket_loss":
        metadata = pathlib.Path(args[args.index("--metadata-file") + 1])
        metadata.write_text(json.dumps({{"containerimage.digest": "sha256:" + "0" * 64}}))
        # Job 270185 uploaded its *rootfs.tar, so the export completed too.
        for index, argument in enumerate(args):
            if argument == "--output" and args[index + 1].startswith("type=tar,dest="):
                pathlib.Path(args[index + 1].split("dest=", 1)[1]).write_bytes(b"fixture rootfs tar")
    sys.exit(1)
# WI#1235: attempt 1 fails transiently and leaves a metadata file behind,
# attempt 2 fails for real without writing one. The verification must not
# accept the stale digest from attempt 1.
if mode == "fail_once_stale_metadata":
    if count == 1:
        print("ERROR: failed to push registry.invalid/example/worker/worker-opencode2:tag: failed to authorize: failed to fetch oauth token: unexpected status from POST request to https://git.lunarwing.invalid/jwt/auth: 429 Too Many Requests: Retry later", file=sys.stderr)
        metadata = pathlib.Path(args[args.index("--metadata-file") + 1])
        metadata.write_text(json.dumps({{"containerimage.digest": "sha256:" + "0" * 64}}))
        sys.exit(1)
    print("ERROR: failed to solve: process \\"/bin/sh -c make\\" did not complete successfully: exit code: 2", file=sys.stderr)
    sys.exit(1)
if mode == "fail_package":
    print("E: Unable to locate package definitely-not-a-real-package", file=sys.stderr)
    sys.exit(100)
metadata = pathlib.Path(args[args.index("--metadata-file") + 1])
metadata.write_text(json.dumps({{"containerimage.digest": "sha256:" + "0" * 64}}))
for index, argument in enumerate(args):
    if argument == "--output" and args[index + 1].startswith("type=tar,dest="):
        destination = pathlib.Path(args[index + 1].split("dest=", 1)[1])
        destination.write_bytes(b"fixture rootfs tar")
""")
        self.env = {
            **os.environ,
            "PATH": str(self.bin),
            "HOME": str(self.root / "home"),
            "BUILD_CALLS": str(self.log),
            "BUILDCTL_STATE": str(self.root / "buildctl-count"),
            "CI_COMMIT_SHA": "1" * 40,
            "CI_JOB_ID": "2",
            "CI_PIPELINE_ID": "3",
            "CI_PROJECT_DIR": str(self.root),
            "CI_REGISTRY": "registry.invalid",
            "CI_REGISTRY_IMAGE": "registry.invalid/example/worker",
            "CI_REGISTRY_USER": "fixture",
            "CI_REGISTRY_PASSWORD": "fixture",
            "CI_SERVER_HOST": "git.lunarwing.invalid",
            "REGISTRY_TOKEN_FILE": str(self.root / "registry-token"),
            "REGISTRY_MANIFEST_FILE": str(self.root / "registry-manifest"),
            "REGISTRY_HEADERS": "",
            "METADATA_STATES": str(self.root / "metadata-states.txt"),
        }

    def write_shim(self, name, source):
        path = self.bin / name
        path.unlink(missing_ok=True)
        path.write_text(source, encoding="utf-8")
        path.chmod(0o755)

    def run_build(self):
        self.log.unlink(missing_ok=True)
        self.sleeps.unlink(missing_ok=True)
        pathlib.Path(self.env["METADATA_STATES"]).unlink(missing_ok=True)
        return subprocess.run(
            ["sh", str(self.script), "opencode2"], cwd=self.root, env=self.env,
            capture_output=True, text=True, timeout=30,
        )

    def recorded_sleeps(self) -> list[int]:
        if not self.sleeps.exists():
            return []
        return [int(line) for line in self.sleeps.read_text().split()]

    def run_with_download_trace(self, trace, fail_call="all"):
        pathlib.Path(self.env["BUILDCTL_STATE"]).unlink(missing_ok=True)
        self.env.update(BUILDCTL_MODE="fail_download", DOWNLOAD_FAIL_CALL=fail_call, DOWNLOAD_TRACE=trace)
        return self.run_build()

    @staticmethod
    def run_error(step, command, code=1):
        return f'#{step} ERROR: process "{command}" did not complete successfully: exit code: {code}\n'

    # WI#1235 helpers. The pushed digest is the one the buildctl shim writes
    # into the metadata file, so a test that wants the verification to succeed
    # must make the registry serve exactly that digest.
    PUSHED_DIGEST = "sha256:" + "0" * 64
    CANDIDATE_REF = "registry.invalid/example/worker/worker-opencode2:" + "1" * 40 + "-3-2"

    def serve_registry(self, digest=None, headers=True, manifest=True):
        if manifest:
            pathlib.Path(self.env["REGISTRY_MANIFEST_FILE"]).write_text(
                json.dumps({
                    "schemaVersion": 2,
                    "config": {"digest": "sha256:" + "8" * 64, "size": 1},
                    "layers": [],
                }),
                encoding="utf-8",
            )
        if headers:
            self.env["REGISTRY_HEADERS"] = (
                "  HTTP/1.1 200 OK\r\n"
                f"  Docker-Content-Digest: {digest or self.PUSHED_DIGEST}\r\n"
            )

    def serve_token(self):
        pathlib.Path(self.env["REGISTRY_TOKEN_FILE"]).write_text(
            json.dumps({"token": "fixture-pull-token"}), encoding="utf-8",
        )

    def registry_urls(self) -> list[str]:
        if not self.wget_calls.exists():
            return []
        return self.wget_calls.read_text().splitlines()

    def run_post_push(self, mode, **registry):
        """Run the build with the post-push daemon death on the first attempt."""
        pathlib.Path(self.env["BUILDCTL_STATE"]).unlink(missing_ok=True)
        self.wget_calls.unlink(missing_ok=True)
        self.env["BUILDCTL_MODE"] = mode
        self.serve_token()
        self.serve_registry(**registry)
        return self.run_build()

    def test_post_push_socket_loss_with_published_digest_succeeds(self):
        # Pipeline 10257 job 270185: the image was fully built and pushed, then
        # the rootless buildkitd died. The registry still serves the recorded
        # digest, so the attempt must count as successful — no rebuild, no
        # retry, and the clean rebuild still runs.
        result = self.run_post_push("post_push_socket_loss")
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        # The failed candidate attempt and the clean rebuild, nothing between.
        self.assertEqual(len(calls), 2)
        self.assertNotIn("--no-cache", calls[0])
        self.assertIn("--no-cache", calls[1])
        self.assertIn("the registry still serves that digest", result.stderr)
        self.assertNotIn("not retrying", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [])
        self.assertIn(f"Published reproducible candidate {self.CANDIDATE_REF}@{self.PUSHED_DIGEST}",
                      result.stdout + result.stderr)
        # The published digest reaches the env file the downstream jobs read.
        env_file = self.root / "worker-image.env"
        self.assertIn(f"WORKER_IMAGE_DIGEST={self.PUSHED_DIGEST}", env_file.read_text())

    def test_post_push_socket_loss_verifies_the_candidate_tag(self):
        # The verification must ask for the reference the attempt pushed, not
        # an arbitrary tag, and must use a pull-scoped token for its repository.
        result = self.run_post_push("post_push_socket_loss")
        self.assertEqual(result.returncode, 0, result.stderr)
        urls = self.registry_urls()
        self.assertEqual(len(urls), 2, urls)
        self.assertIn("scope=repository:example/worker/worker-opencode2:pull", urls[0])
        self.assertTrue(
            urls[1].endswith(f"/v2/example/worker/worker-opencode2/manifests/{'1' * 40}-3-2"),
            urls[1],
        )

    def test_post_push_socket_loss_with_mismatched_digest_fails_closed(self):
        # A registry that serves some other digest proves nothing about this
        # attempt: the verification must refuse and the ladder must take over.
        result = self.run_post_push(
            "post_push_socket_loss", digest="sha256:" + "f" * 64,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not retrying", result.stderr)
        self.assertIn("the registry serves sha256:" + "f" * 64, result.stderr)
        self.assertEqual(self.recorded_sleeps(), [])

    def test_post_push_socket_loss_with_registry_refusal_fails_closed(self):
        # 401/403/404 shape: no manifest comes back, so nothing is proven and
        # the job must fail on the first attempt.
        result = self.run_post_push("post_push_socket_loss", manifest=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not retrying", result.stderr)
        self.assertIn("did not return a manifest", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [])

    def test_post_push_socket_loss_without_a_token_fails_closed(self):
        pathlib.Path(self.env["BUILDCTL_STATE"]).unlink(missing_ok=True)
        self.wget_calls.unlink(missing_ok=True)
        self.env["BUILDCTL_MODE"] = "post_push_socket_loss"
        self.env["REGISTRY_HEADERS"] = ""
        self.env["REGISTRY_TOKEN_FILE"] = str(self.root / "absent-token")
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not obtain a registry pull token", result.stderr)
        self.assertIn("not retrying", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [])

    def test_post_push_socket_loss_without_metadata_fails_closed(self):
        # The daemon died before buildctl flushed the metadata file, so nothing
        # proves the image was published. There is no blanket socket-loss retry
        # ladder: an unprovable attempt fails closed and recovery is a manual
        # retry, as it was for job 270185's sibling 270315.
        result = self.run_post_push("post_push_socket_loss_no_metadata")
        self.assertNotEqual(result.returncode, 0)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        self.assertEqual(len(calls), 1)
        self.assertIn("not retrying", result.stderr)
        self.assertNotIn("the registry still serves that digest", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [])
        # The registry must not even be consulted without a recorded digest.
        self.assertEqual(self.registry_urls(), [])

    def test_metadata_is_truncated_before_every_attempt(self):
        # Attempt 1 fails transiently and leaves a digest behind; attempt 2
        # fails for real. The retry must not be able to verify a digest an
        # earlier attempt wrote, so the loop truncates the metadata file first
        # and attempt 2 starts with an empty one.
        pathlib.Path(self.env["BUILDCTL_STATE"]).unlink(missing_ok=True)
        self.wget_calls.unlink(missing_ok=True)
        self.env["BUILDCTL_MODE"] = "fail_once_stale_metadata"
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        self.assertEqual(len(calls), 2)
        states = pathlib.Path(self.env["METADATA_STATES"]).read_text().split()
        self.assertEqual(states, ["1", "empty", "2", "empty"])
        self.assertIn("transient registry push error", result.stderr)
        self.assertIn("not retrying", result.stderr)
        self.assertNotIn("the registry still serves that digest", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [47])

    def test_socket_loss_inside_a_failing_step_is_not_retried(self):
        # A genuine RUN failure whose command merely mentions the socket path
        # must still exit on the first attempt: nothing classifies the socket
        # path on its own.
        trace = (
            "#9 1.234 connecting to unix:///run/user/1000/buildkit/buildkitd.sock\n"
            + self.run_error(9, "/bin/sh -c curl unix:///run/user/1000/buildkit/buildkitd.sock")
        )
        result = self.run_with_download_trace(trace)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(len(self.log.read_text().splitlines()), 1)
        self.assertIn("not retrying", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [])

    def test_checkout_digest_reaches_candidate_and_clean_rebuild(self):
        # Changing the checkout catches hardcoded/stale digests; inspect the
        # actual buildctl argv, so dropping the build-arg forwarding is caught.
        for revision in ("first", "second"):
            with self.subTest(revision=revision):
                self.wrapper.write_text(f"#!/bin/sh\n# {revision} wrapper\n", encoding="utf-8")
                digest = hashlib.sha256(self.wrapper.read_bytes()).hexdigest()
                result = self.run_build()
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = [json.loads(line) for line in self.log.read_text().splitlines()]
                self.assertEqual(len(calls), 2)
                self.assertNotIn("--no-cache", calls[0])
                self.assertIn("--no-cache", calls[1])
                for args in calls:
                    self.assertIn("--progress=plain", args)
                    options = [args[i + 1] for i, arg in enumerate(args) if arg == "--opt"]
                    anchors = [arg for arg in options if arg.startswith("build-arg:LUNARWING_WRAPPER_SHA256=")]
                    self.assertEqual(anchors, [f"build-arg:LUNARWING_WRAPPER_SHA256={digest}"])

    def test_missing_wrapper_fails_before_build(self):
        self.wrapper.unlink()
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot hash", result.stderr)
        self.assertFalse(self.log.exists())

    def test_failed_hash_command_fails_even_with_valid_looking_output(self):
        self.write_shim("sha256sum", "#!/bin/sh\nprintf '%064d  -\\n' 0\nexit 1\n")
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot hash", result.stderr)
        self.assertFalse(self.log.exists())

    def test_malformed_wrapper_digest_fails_before_build(self):
        for digest in ("", "a" * 63, "a" * 65, "g" * 64):
            with self.subTest(digest=digest):
                self.write_shim("sha256sum", f"#!/bin/sh\nprintf '%s  -\\n' '{digest}'\n")
                result = self.run_build()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("invalid wrapper sha256", result.stderr)
                self.assertFalse(self.log.exists())

    def test_transient_registry_auth_push_failure_is_retried(self):
        # Pipeline 5984: a jwt/auth 429 at the push step must not fail the job.
        self.env["BUILDCTL_MODE"] = "fail_once"
        result = self.run_build()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        # Candidate attempt (failed push) + candidate retry + clean rebuild.
        self.assertEqual(len(calls), 3)
        self.assertNotIn("--no-cache", calls[0])
        self.assertNotIn("--no-cache", calls[1])
        self.assertIn("--no-cache", calls[2])
        self.assertIn("transient registry push error", result.stderr)
        # The retry message must report the current max-attempts count.
        self.assertIn("/8", result.stderr)

    def test_registry_push_transient_statuses_are_retried(self):
        reasons = {
            "499": "status code 499: Client Closed Request",
            "502": "Bad Gateway",
            "503": "Service Unavailable",
            "504": "Gateway Timeout",
        }
        for method in ("PUT", "PATCH"):
            for status, reason in reasons.items():
                with self.subTest(method=method, status=status):
                    (self.root / "buildctl-count").unlink(missing_ok=True)
                    self.env["BUILDCTL_MODE"] = "fail_push_trace_once"
                    self.env["PUSH_TRACE_LINE"] = (
                        "ERROR: failed to push registry.invalid/example/worker/worker-opencode2:tag: "
                        f"unexpected status from {method} request to "
                        "https://registry.invalid/v2/example/worker/worker-opencode2/"
                        f"blobs/uploads/fixture: {status} {reason}"
                    )
                    result = self.run_build()
                    self.assertEqual(result.returncode, 0, result.stderr)
                    calls = self.log.read_text().splitlines()
                    self.assertEqual(len(calls), 3)
                    self.assertIn("transient registry push error", result.stderr)
                    self.assertEqual(self.recorded_sleeps(), [47])

    def test_job_178891_registry_499_trace_is_retried(self):
        self.env["CI_REGISTRY"] = "registry.git.lunarwing.org"
        self.env["BUILDCTL_MODE"] = "fail_push_trace_once"
        self.env["PUSH_TRACE_LINE"] = (
            "2026-11-14T21:37:43.409091Z 01O #52 ERROR: failed to push "
            "registry.git.lunarwing.org/lunarwing/lunarwing2/worker-opencode2:"
            "fcb07a8e8abd3d101db013754236818b0aa99cd1-7855-178891: "
            "unexpected status from PUT request to "
            "https://registry.git.lunarwing.org/v2/lunarwing/lunarwing2/"
            "worker-opencode2/blobs/uploads/fixture: "
            "499 status code 499: Client Closed Request"
        )
        result = self.run_build()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.log.read_text().splitlines()
        self.assertEqual(len(calls), 3)
        self.assertIn("transient registry push error", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [47])

    def test_registry_push_refusal_statuses_are_not_retried(self):
        reasons = {
            "401": "Unauthorized",
            "403": "Forbidden",
            "404": "Not Found",
        }
        for method in ("PUT", "PATCH"):
            for status, reason in reasons.items():
                with self.subTest(method=method, status=status):
                    (self.root / "buildctl-count").unlink(missing_ok=True)
                    self.env["BUILDCTL_MODE"] = "fail_push_trace_once"
                    self.env["PUSH_TRACE_LINE"] = (
                        "ERROR: failed to push registry.invalid/example/worker/worker-opencode2:tag: "
                        f"unexpected status from {method} request to "
                        "https://registry.invalid/v2/example/worker/worker-opencode2/"
                        f"blobs/uploads/fixture: {status} {reason}"
                    )
                    result = self.run_build()
                    self.assertNotEqual(result.returncode, 0)
                    calls = self.log.read_text().splitlines()
                    self.assertEqual(len(calls), 1)
                    self.assertIn("not retrying", result.stderr)
                    self.assertNotIn("transient registry push error", result.stderr)
                    self.assertEqual(self.recorded_sleeps(), [])

    def test_registry_push_transient_status_on_other_host_is_not_retried(self):
        self.env["BUILDCTL_MODE"] = "fail_push_trace_once"
        self.env["PUSH_TRACE_LINE"] = (
            "ERROR: failed to push registry.invalid/example/worker/worker-opencode2:tag: "
            "unexpected status from PUT request to "
            "https://registry.other.invalid/v2/example/worker/worker-opencode2/"
            "blobs/uploads/fixture: 502 Bad Gateway"
        )
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(self.log.read_text().splitlines()), 1)
        self.assertIn("not retrying", result.stderr)
        self.assertNotIn("transient registry push error", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [])

    def test_registry_push_status_prefix_is_not_retried(self):
        self.env["BUILDCTL_MODE"] = "fail_push_trace_once"
        self.env["PUSH_TRACE_LINE"] = (
            "ERROR: failed to push registry.invalid/example/worker/worker-opencode2:tag: "
            "unexpected status from PUT request to "
            "https://registry.invalid/v2/example/worker/worker-opencode2/"
            "blobs/uploads/fixture: 5020 Bad Gateway"
        )
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(self.log.read_text().splitlines()), 1)
        self.assertIn("not retrying", result.stderr)
        self.assertNotIn("transient registry push error", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [])

    def test_persistent_transient_failure_exhausts_retries(self):
        self.env["BUILDCTL_MODE"] = "fail_always"
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        # Initial attempt plus seven retries; the clean rebuild never runs.
        self.assertEqual(len(calls), 8)
        for args in calls:
            self.assertNotIn("--no-cache", args)
        self.assertIn("not retrying", result.stderr)

    def test_push_backoff_doubles_from_45s_across_eight_attempts(self):
        # Pipeline 6252's sustained 19-minute burst outlasted the previous
        # 6-attempt/~15-minute window. The curve must keep its 45 s base and
        # its doubling across exactly 8 attempts: the seven retry rungs
        # 45+90+180+360+720+1440+2880 sum to 5715 s (~95.25 min) of
        # sleeping, inside the candidate job's 8 h timeout. A wider curve
        # would grow past that budget, so pin the rungs. The jitter is
        # CI_JOB_ID % 30 (run-205 NQ-2) and this suite pins CI_JOB_ID=2,
        # so the rungs assert exactly (run-205 NQ-1: the old PID-jitter
        # envelope bound failed about one run in five — the bases alone
        # sum to 5715 s, not 95*60, so any PID with $$ % 15 >= 12 broke
        # the total bound).
        self.env["BUILDCTL_MODE"] = "fail_always"
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        delays = self.recorded_sleeps()
        expected_bases = [45, 90, 180, 360, 720, 1440, 2880]
        jitter = int(self.env["CI_JOB_ID"]) % 30
        self.assertEqual(
            delays,
            [base + jitter for base in expected_bases],
            f"jitter {jitter} from CI_JOB_ID={self.env['CI_JOB_ID']}",
        )
        self.assertLessEqual(sum(expected_bases) + 7 * 29, 8 * 3600)

    def test_non_transient_build_failure_is_not_retried(self):
        self.env["BUILDCTL_MODE"] = "fail_compile"
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        calls = self.log.read_text().splitlines()
        self.assertEqual(len(calls), 1)
        self.assertIn("not retrying", result.stderr)

    def test_transient_snapshot_failure_is_retried(self):
        self.env["BUILDCTL_MODE"] = "fail_snapshot_once"
        result = self.run_build()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        self.assertEqual(len(calls), 3)
        self.assertNotIn("--no-cache", calls[1])
        self.assertIn("--no-cache", calls[2])
        self.assertIn("transient snapshot.debian.org failure (attempt 1/3)", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [122])

    def test_snapshot_sigkill_during_apt_run_is_retried(self):
        # Pipeline 7174's trace names the snapshot RUN step with "exit code:
        # 137" but buildctl itself exits 1, and BuildKit escapes the inner
        # double quotes of the printed RUN command as \". The stub prints that
        # real shape, so the classifier must match the escaped trace text,
        # not the exit status and not a bare-quote scan.
        self.env["BUILDCTL_MODE"] = "fail_snapshot_killed_once"
        result = self.run_build()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.log.read_text().splitlines()
        self.assertEqual(len(calls), 3)
        self.assertIn("transient snapshot.debian.org failure (attempt 1/3)", result.stderr)

    def test_snapshot_timeout_during_apt_run_is_retried(self):
        self.env["BUILDCTL_MODE"] = "fail_snapshot_timeout_once"
        result = self.run_build()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.log.read_text().splitlines()
        self.assertEqual(len(calls), 3)
        self.assertIn("transient snapshot.debian.org failure (attempt 1/3)", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [122])

    def test_compile_sigkill_with_snapshot_step_header_is_not_retried(self):
        # VK-1: BuildKit prints every Dockerfile step header, including the
        # snapshot source setup. That unrelated text must not classify a bun
        # compile killed with 137 as an apt/snapshot failure.
        self.env["BUILDCTL_MODE"] = "fail_compile_killed_after_snapshot_header"
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        calls = self.log.read_text().splitlines()
        self.assertEqual(len(calls), 1)
        self.assertIn("not retrying", result.stderr)
        self.assertNotIn("transient snapshot.debian.org", result.stderr)

    def test_snapshot_delay_warning_alone_is_not_retried(self):
        # apt prints "W: Tried to start delayed item … snapshot.debian.org"
        # while merely slow, even on a step that later succeeds; that warning
        # must not turn a later genuine failure into a snapshot retry.
        self.env["BUILDCTL_MODE"] = "fail_compile_after_snapshot_delay_warning"
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        calls = self.log.read_text().splitlines()
        self.assertEqual(len(calls), 1)
        self.assertIn("not retrying", result.stderr)
        self.assertNotIn("transient snapshot.debian.org", result.stderr)

    def test_persistent_snapshot_failure_exhausts_own_budget(self):
        self.env["BUILDCTL_MODE"] = "fail_snapshot_always"
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        self.assertEqual(len(calls), 3)
        for args in calls:
            self.assertNotIn("--no-cache", args)
        self.assertEqual(self.recorded_sleeps(), [122, 302])
        self.assertIn("failure (attempt 1/3)", result.stderr)
        self.assertIn("failure (attempt 2/3)", result.stderr)
        self.assertIn("not retrying", result.stderr)

    def test_package_resolution_failure_is_not_retried(self):
        self.env["BUILDCTL_MODE"] = "fail_package"
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        calls = self.log.read_text().splitlines()
        self.assertEqual(len(calls), 1)
        self.assertIn("not retrying", result.stderr)
        self.assertNotIn("transient snapshot.debian.org", result.stderr)

    def test_job_204104_promisor_drop_is_retried(self):
        trace = JOB_204104_TRACE.read_text(encoding="utf-8")
        result = self.run_with_download_trace(trace, "1")
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        # Candidate attempt (dropped) + candidate retry + clean rebuild.
        self.assertEqual(len(calls), 3)
        self.assertNotIn("--no-cache", calls[1])
        self.assertIn("--no-cache", calls[2])
        self.assertIn("transient download failure (attempt 1/3)", result.stderr)
        self.assertNotIn("not retrying", result.stderr)
        self.assertEqual(self.recorded_sleeps(), [62])

    def test_job_204104_promisor_failure_without_rpc_error_is_not_retried(self):
        trace = JOB_204104_TRACE.read_text(encoding="utf-8")
        result = self.run_with_download_trace(
            "".join(line for line in trace.splitlines(keepends=True) if "RPC failed" not in line)
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(len(self.log.read_text().splitlines()), 1)
        self.assertEqual(self.recorded_sleeps(), [])

    def npm_exhausted_trace(self):
        return (
            "#14 3.001 npm error code ECONNRESET\n"
            "#14 3.002 worker-download-retry: transient download retries exhausted (exit 1)\n"
            + self.run_error(14, "/bin/sh -c wdr_retry 'npm ci' '-' 'npm ci' && npm test")
        )

    def test_exhausted_npm_download_is_retried_on_both_builds(self):
        for fail_call, expected in (("1", [False, False, True]), ("2", [False, True, True])):
            with self.subTest(fail_call=fail_call):
                result = self.run_with_download_trace(self.npm_exhausted_trace(), fail_call)
                self.assertEqual(result.returncode, 0, result.stderr)
                calls = [json.loads(line) for line in self.log.read_text().splitlines()]
                self.assertEqual(["--no-cache" in args for args in calls], expected)
                self.assertIn("transient download failure (attempt 1/3)", result.stderr)
                self.assertEqual(self.recorded_sleeps(), [62])

    def test_persistent_download_failure_exhausts_own_budget(self):
        result = self.run_with_download_trace(self.npm_exhausted_trace())
        self.assertNotEqual(result.returncode, 0)
        calls = self.log.read_text().splitlines()
        # Three download attempts, then the candidate gives up; the clean
        # rebuild never runs.
        self.assertEqual(len(calls), 3)
        self.assertEqual(self.recorded_sleeps(), [62, 62])
        self.assertIn("failure (attempt 1/3)", result.stderr)
        self.assertIn("failure (attempt 2/3)", result.stderr)
        self.assertIn("not retrying", result.stderr)

    def test_recovered_download_does_not_retry_later_failing_test(self):
        for test_step in (14, 18):
            with self.subTest(same_step=test_step == 14):
                command = "/bin/bash -o pipefail -c set -eu; "
                if test_step == 14:
                    command += "wdr_retry 'pnpm install' '-' 'pnpm install --frozen-lockfile'; "
                trace = (
                    "#14 0.681 error: RPC failed; curl 55 Failed sending data to the peer\n"
                    "#14 0.681 worker-download-retry: attempt 1/3 failed; retrying in 20s\n"
                    "#14 29.90 Done installing\n"
                    f"#{test_step} 31.25 FAIL worker.test.ts > expected a supported response, got ECONNRESET\n"
                    + self.run_error(test_step, command + "pnpm exec vitest run")
                )
                result = self.run_with_download_trace(trace)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(len(self.log.read_text().splitlines()), 1)
                self.assertIn("not retrying", result.stderr)
                self.assertEqual(self.recorded_sleeps(), [])

    def test_retry_marker_must_be_terminal_and_belong_to_the_failing_step(self):
        trace = self.npm_exhausted_trace()
        progress, error = trace.rstrip("\n").rsplit("\n", 1)
        cases = {
            "marker in another step": progress.replace("#14 ", "#7 ") + "\n" + error + "\n",
            "mismatched exit": trace.replace("exit code: 1", "exit code: 2"),
            "later output": progress + "\n#14 5.000 FAIL npm test\n" + error + "\n",
            "second failing step": trace + self.run_error(18, "/bin/sh -c make"),
        }
        for label, log in cases.items():
            with self.subTest(case=label):
                result = self.run_with_download_trace(log)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(len(self.log.read_text().splitlines()), 1)
                self.assertEqual(self.recorded_sleeps(), [])

    def test_pin_and_integrity_failures_are_not_retried(self):
        # WI#862 point 4: a pin mismatch, EINTEGRITY, a sha256sum -c
        # mismatch, a failing test in an install-and-test step, and a 403
        # must each end the job on the first attempt.
        cases = {
            "pin mismatch": "error: pathspec 'deadbeef' did not match any file(s) known to git",
            "EINTEGRITY": "npm error code EINTEGRITY\nnpm error sha512-abc integrity checksum failed",
            "checksum": "example.rpm: FAILED\nsha256sum: WARNING: 1 computed checksum did NOT match",
            "failing test": "not ok 7 - lunarwing bridge rejects a malformed envelope\n# failed 1 test",
            "403": "fatal: unable to access 'https://git.lunarwing.org/lunarwing/lunardepth.git/': The requested URL returned error: 403",
        }
        for label, line in cases.items():
            with self.subTest(case=label):
                trace = "\n".join(f"#14 30.0 {part}" for part in line.splitlines()) + "\n"
                trace += self.run_error(14, "/bin/sh -c wdr_retry 'npm ci' '-' 'npm ci' && npm test")
                result = self.run_with_download_trace(trace)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(len(self.log.read_text().splitlines()), 1)
                self.assertIn("not retrying", result.stderr)
                self.assertNotIn("transient download failure", result.stderr)
                self.assertEqual(self.recorded_sleeps(), [])

    def test_compile_error_is_not_retried(self):
        self.env["BUILDCTL_MODE"] = "fail_compile"
        result = self.run_build()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(self.log.read_text().splitlines()), 1)
        self.assertIn("not retrying", result.stderr)
        self.assertNotIn("transient download failure", result.stderr)

    def test_every_worker_dockerfile_apt_call_has_a_time_limit(self):
        for lane in (
            "kimicode4lunarwing",
            "lunardepth4lunarwing",
            "opencode4lunarwing",
            "opencode2.4lunarwing",
            "pebble4lunarwing",
        ):
            with self.subTest(lane=lane):
                lines = (ROOT / lane / "Dockerfile").read_text().splitlines()
                apt_lines = [
                    line
                    for line in lines
                    if "apt-get" in line and not line.lstrip().startswith("#")
                ]
                self.assertEqual(len(apt_lines), 8)
                for line in apt_lines:
                    self.assertIn("Acquire::https::Timeout=60", line)
                    if " update" in line:
                        self.assertIn("timeout -k 30 240 apt-get -o ", line)
                        self.assertIn("--error-on=any", line)
                        expected_retries = 3 if line.startswith("      ") else 0
                        self.assertIn(f"Acquire::Retries={expected_retries}", line)
                    elif " install" in line:
                        # WI#1176 bounds each install separately. Only the
                        # WITH_TOOLCHAINS install (six-space continuation)
                        # gets 1800 s for build-essential/clang.
                        if line.startswith("      "):
                            self.assertIn("timeout -k 30 1800 apt-get -o ", line)
                        else:
                            self.assertIn("timeout -k 30 1200 apt-get -o ", line)
                        if "Acquire::Retries=0" in line:
                            self.assertIn("--no-install-recommends apt;", line)
                        else:
                            self.assertIn("Acquire::Retries=3", line)
                    else:
                        self.fail(f"unrecognized apt command in {lane}: {line}")


if __name__ == "__main__":
    unittest.main()
