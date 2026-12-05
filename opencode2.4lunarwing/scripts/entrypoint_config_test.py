#!/usr/bin/env python3
"""Run the real boot configuration as non-root with the image's 0444 source.

Only container paths are relocated; stop before health/server startup. Root
CI/builds drop to uid 10003, while developer runs use their non-root uid.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import time
import unittest


LANE = Path(__file__).resolve().parent.parent
ENDPOINT = "https://gateway.example.test/openai/v1/"


class EntrypointConfigTests(unittest.TestCase):
    def setUp(self) -> None:
        # The CLI regression executes a fake binary; /tmp is noexec on some hosts.
        temporary = tempfile.TemporaryDirectory(prefix="opencode2-boot-", dir=LANE)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.root.chmod(0o755)
        self.app = self.root / "app"
        self.home = self.root / "home"
        self.workspace = self.root / "workspace"
        for path in (self.app / "config", self.app / "scripts", self.home, self.workspace):
            path.mkdir(parents=True)
        self.source = self.app / "config/opencode2.json"
        self.baked = (LANE / "config/opencode2.json").read_text().replace(
            "http://set-opencode2-base-url.invalid/openai/v1/", ENDPOINT,
        )
        self.source.write_text(self.baked)
        self.source.chmod(0o444)
        self.source.parent.chmod(0o555)
        shutil.copyfile(LANE / "scripts/study_notes_config.py",
                        self.app / "scripts/study_notes_config.py")
        self.target = self.workspace / ".opencode/opencode2.json"
        self.env = {
            "PATH": os.environ["PATH"], "HOME": str(self.home),
            "TMPDIR": str(self.root), "WORKSPACE_ROOT": str(self.workspace),
        }
        self.identity = {}
        if os.geteuid() == 0:
            for path in (self.home, self.workspace):
                os.chown(path, 10003, 10003)
            self.identity = {"user": 10003, "group": 10003, "extra_groups": []}

    def run_boot(self, **overrides: str) -> subprocess.CompletedProcess:
        entrypoint = (LANE / "entrypoint.sh").read_text()
        boundary = "# ── always start the health server"
        self.assertIn(boundary, entrypoint)
        script = entrypoint.split(boundary, 1)[0]
        script = script.replace("/app/", str(self.app) + "/")
        script = script.replace("/home/opencode2/", str(self.home) + "/")
        # Do not let a root CI invocation accidentally bypass the permissions
        # regression this harness exists to catch.
        script = 'test "$EUID" -ne 0 || exit 99\n' + script
        return subprocess.run(
            ["bash"], input=script, text=True, capture_output=True, timeout=15,
            env={**self.env, **overrides}, cwd=self.root, **self.identity,
        )

    def boot(self, **overrides: str) -> dict:
        result = self.run_boot(**overrides)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.source.stat().st_mode & 0o777, 0o444)
        self.assertEqual(self.source.read_text(), self.baked)
        return json.loads(self.target.read_text())

    def test_console_credential_requires_explicit_opt_in(self) -> None:
        for credential in ("fixture-console-credential", ""):
            for opt_in in (None, "0", "false", "no", "off"):
                with self.subTest(credential=bool(credential), opt_in=opt_in):
                    overrides = {"OPENCODE_API_KEY": credential}
                    if opt_in is not None:
                        overrides["LUNARWING_ALLOW_OPENCODE_CONSOLE_CREDENTIAL"] = opt_in
                    result = self.run_boot(**overrides)
                    self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                    self.assertIn("OPENCODE_API_KEY is present", result.stderr)
                    self.assertIn("LUNARWING_ALLOW_OPENCODE_CONSOLE_CREDENTIAL=1", result.stderr)
                    if credential:
                        self.assertNotIn(credential, result.stdout + result.stderr)

    def test_console_credential_opt_in_warns_without_disclosing_it(self) -> None:
        credential = "fixture-console-credential"
        result = self.run_boot(
            OPENCODE_API_KEY=credential,
            LUNARWING_ALLOW_OPENCODE_CONSOLE_CREDENTIAL="1",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("WARNING: OPENCODE_API_KEY is present", result.stdout)
        self.assertIn("operator acknowledged", result.stdout)
        self.assertNotIn(credential, result.stdout + result.stderr)
        self.assertTrue(self.target.exists())

    def test_console_credential_opt_in_must_be_boolean(self) -> None:
        result = self.run_boot(LUNARWING_ALLOW_OPENCODE_CONSOLE_CREDENTIAL="sometimes")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("must be a boolean", result.stderr)

    def assert_split_console_credential_refused(self, role: str) -> None:
        credential = "fixture-console-credential"
        result = self.run_boot(
            LUNARWING_CONTAINER_ROLE=role,
            OPENCODE2_TASK_UID=str(self.identity.get("user", os.geteuid())),
            OPENCODE_API_KEY=credential,
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("OPENCODE_API_KEY is present; refusing startup", result.stderr)
        self.assertIn("LUNARWING_ALLOW_OPENCODE_CONSOLE_CREDENTIAL=1", result.stderr)
        self.assertNotIn(credential, result.stdout + result.stderr)
        self.assertFalse(self.target.exists(), "refusal must precede task configuration")

    def test_split_task_console_credential_requires_opt_in(self) -> None:
        self.assert_split_console_credential_refused("split-task")

    def test_split_bridge_console_credential_requires_opt_in(self) -> None:
        self.assert_split_console_credential_refused("split-bridge")

    def test_managed_overrides_work_on_first_boot_and_restart(self) -> None:
        service = self.home / ".config/opencode/service.json"
        overrides = {
            "OPENCODE2_BASE_URL": "https://override.example.test/v1/",
            "OPENCODE2_MODEL": "test-model",
            "PASEO_URL": "https://paseo.example.test/",
            "PASEO_TOKEN": "fixture-token",
        }
        for boot in range(2):
            with self.subTest(boot=boot):
                config = self.boot(**overrides)
                provider = next(iter(config["providers"].values()))
                self.assertEqual(provider["settings"]["baseURL"], overrides["OPENCODE2_BASE_URL"])
                self.assertTrue(config["model"].endswith("/test-model"))
                self.assertEqual(config["mcp"]["paseo"]["url"], "https://paseo.example.test/mcp/agents")
                self.assertEqual(config["share"], "disabled")
                self.assertEqual(config["update"], "disable")
                self.assertTrue(self.target.stat().st_mode & 0o200)
                self.assertEqual(json.loads(service.read_text()), {"disabled": True})
                # Simulate the mutable files left behind by an earlier boot.
                self.target.write_text('{"share": "auto", "update": "enable"}')
                # WI#427: v2.0.32+ stores remote as a route object and keeps
                # consent separately; a restart must discard both too.
                service.write_text(json.dumps({
                    "disabled": False, "hostname": "0.0.0.0",
                    "remote": {"route": "0123456789abcdef"}, "remoteAccepted": True,
                }))

    def test_paseo_only_can_edit_the_materialized_config(self) -> None:
        config = self.boot(PASEO_URL="https://paseo.example.test", PASEO_TOKEN="fixture-token")
        self.assertEqual(config["mcp"]["paseo"]["headers"]["Authorization"], "Bearer fixture-token")
        self.assertEqual(config["share"], "disabled")

    def test_service_default_uses_home_without_overrides(self) -> None:
        self.boot()
        self.assertTrue(self.target.is_symlink())
        service = self.home / ".config/opencode/service.json"
        self.assertEqual(json.loads(service.read_text()), {"disabled": True})

    def test_service_default_honours_xdg_config_home(self) -> None:
        xdg = self.home / "custom-config"
        self.boot(XDG_CONFIG_HOME=str(xdg))
        self.assertEqual(json.loads((xdg / "opencode/service.json").read_text()), {"disabled": True})
        self.assertFalse((self.home / ".config/opencode/service.json").exists())

    def test_service_reset_honours_opencode_config_dir(self) -> None:
        # FB-7: upstream reads the service config from $OPENCODE_CONFIG_DIR
        # when set, so the reset must land there, not in ~/.config/opencode.
        custom = self.root / "custom-config"
        custom.mkdir()
        if os.geteuid() == 0:
            os.chown(custom, 10003, 10003)
        self.boot(OPENCODE_CONFIG_DIR=str(custom))
        self.assertEqual(json.loads((custom / "service.json").read_text()), {"disabled": True})
        self.assertFalse((self.home / ".config/opencode/service.json").exists())

    def test_service_reset_survives_plants_at_the_service_path(self) -> None:
        # FB-6: a FIFO, directory, or symlink planted at the reset path must
        # not hang the boot, crash it, or redirect the write through the
        # symlink onto the agent's own file.
        agent_file = self.home / "agent-file.json"
        agent_file.write_text('{"agent": "kept"}')
        service = self.home / ".config/opencode/service.json"

        def own(path: Path) -> None:
            if os.geteuid() == 0:
                os.chown(path, 10003, 10003, follow_symlinks=False)

        for plant in ("fifo", "dir", "symlink"):
            with self.subTest(plant=plant):
                service.unlink(missing_ok=True)
                service.parent.mkdir(parents=True, exist_ok=True)
                own(service.parent)
                own(service.parent.parent)
                if plant == "fifo":
                    os.mkfifo(service)
                    own(service)
                elif plant == "dir":
                    service.mkdir()
                    (service / "planted").write_text("x")
                    own(service)
                else:
                    os.symlink(agent_file, service)
                    own(service)
                self.boot()
                self.assertFalse(service.is_symlink())
                self.assertTrue(service.is_file())
                self.assertEqual(json.loads(service.read_text()), {"disabled": True})
                if plant == "symlink":
                    self.assertEqual(agent_file.read_text(), '{"agent": "kept"}')

    def test_config_path_survives_agent_plants(self) -> None:
        # WI#1039: the target and its parent are in the agent's own workspace
        # mount, so plants of every shape must be replaced, not crash the boot
        # (`set -e`: rm -f on a dir, mkdir -p on a file, ln -sfn into a dir).
        def own(path: Path) -> None:
            if os.geteuid() == 0:
                os.chown(path, 10003, 10003, follow_symlinks=False)

        agent_file = self.workspace / "agent.json"
        agent_file.write_text('{"agent": "kept"}')
        own(agent_file)
        for plant in ("target-fifo", "target-dir", "target-symlink", "opencode2-file"):
            with self.subTest(plant=plant):
                shutil.rmtree(self.workspace / ".opencode", ignore_errors=True)
                parent = self.workspace / ".opencode"
                if plant == "opencode2-file":
                    parent.write_text("not a directory")
                    own(parent)
                else:
                    parent.mkdir()
                    own(parent)
                    if plant == "target-fifo":
                        os.mkfifo(self.target)
                    elif plant == "target-dir":
                        self.target.mkdir()
                        (self.target / "planted").write_text("x")
                    else:
                        self.target.symlink_to(agent_file)
                    own(self.target)
                config = self.boot(OPENCODE2_BASE_URL=ENDPOINT)
                self.assertFalse(self.target.is_symlink())
                self.assertTrue(self.target.is_file())
                self.assertEqual(
                    config["providers"]["tensorzero"]["settings"]["baseURL"], ENDPOINT
                )
                if plant == "target-symlink":
                    self.assertEqual(agent_file.read_text(), '{"agent": "kept"}')

    def test_rendered_base_url_is_recorded_for_the_runtime_check(self) -> None:
        # WI#1039: the /config health endpoint and the runtime smoke compare
        # the effective config against this record, so the boot must write it.
        self.boot(OPENCODE2_BASE_URL=ENDPOINT)
        self.assertEqual(
            (self.workspace / ".opencode/expected-base-url").read_text(), ENDPOINT + "\n"
        )

    def test_record_path_survives_agent_plants(self) -> None:
        # WI#1047: the record sits in the same agent-writable mount as the
        # config. A planted directory crash-loops the boot (set -e), a FIFO
        # blocks the redirect in open() with no timeout at all, and a symlink
        # redirects the write. All three must be replaced by a clean boot.
        record = self.workspace / ".opencode/expected-base-url"
        agent_dir = self.workspace / "agent-dir"
        agent_dir.mkdir()
        (agent_dir / "kept").write_text("x")

        def own(path: Path) -> None:
            if os.geteuid() == 0:
                os.chown(path, 10003, 10003, follow_symlinks=False)

        for plant in ("none", "fifo", "dir", "symlink"):
            with self.subTest(plant=plant):
                shutil.rmtree(self.workspace / ".opencode", ignore_errors=True)
                (self.workspace / ".opencode").mkdir()
                own(self.workspace / ".opencode")
                if plant == "fifo":
                    os.mkfifo(record)
                    own(record)
                elif plant == "dir":
                    record.mkdir()
                    (record / "planted").write_text("x")
                    own(record)
                elif plant == "symlink":
                    record.symlink_to(agent_dir)
                    own(record)
                try:
                    self.boot(OPENCODE2_BASE_URL=ENDPOINT)
                except subprocess.TimeoutExpired:
                    self.fail(f"boot hung on a planted {plant} record")
                self.assertFalse(record.is_symlink())
                self.assertTrue(record.is_file())
                self.assertEqual(record.read_text(), ENDPOINT + "\n")
                self.assertEqual((agent_dir / "kept").read_text(), "x")

    def test_split_bridge_record_snippet_survives_agent_plants(self) -> None:
        # WI#1047: the split launcher repeats the record write with
        # `2>/dev/null || true`, which cannot save a FIFO — the block is in
        # open(), before any error can be discarded. Drive its real snippet.
        launcher = (LANE / "entrypoint-split.sh").read_text()
        start = launcher.index("# WI#1039: the bridge role serves /config")
        end = launcher.index('export WS_STATE_FILE=')
        snippet = launcher[start:end]
        record = self.workspace / ".opencode/expected-base-url"
        record.parent.mkdir()
        # The dropped user needs write access to replace entries in this directory.
        if os.geteuid() == 0:
            os.chown(record.parent, 10003, 10003)
        agent_dir = self.workspace / "agent-dir"
        agent_dir.mkdir()

        def own(path: Path) -> None:
            if os.geteuid() == 0:
                os.chown(path, 10003, 10003, follow_symlinks=False)

        for plant in ("fifo", "dir", "symlink"):
            with self.subTest(plant=plant):
                record.unlink(missing_ok=True)
                if plant == "fifo":
                    os.mkfifo(record)
                elif plant == "dir":
                    record.mkdir()
                else:
                    record.symlink_to(agent_dir)
                own(record)
                result = subprocess.run(
                    ["bash", "-c", snippet], text=True, capture_output=True,
                    timeout=10, env={**self.env, "OPENCODE2_BASE_URL": ENDPOINT},
                    cwd=self.root, **self.identity,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse(record.is_symlink())
                self.assertTrue(record.is_file())
                self.assertEqual(record.read_text(), ENDPOINT + "\n")

    def test_placeholder_alias_must_resolve_to_the_baked_config(self) -> None:        # WI#529 consumer (a): the no-override path links the workspace config
        # at the immutable baked file and the placeholder sentinel reads
        # through that alias. An alias pointing anywhere else must fail loudly
        # rather than have the sentinel grep an unintended file.
        foreign = self.root / "foreign.json"
        foreign.write_text(json.dumps({"share": "disabled"}))
        alias = self.root / "alias.json"
        alias.symlink_to(foreign)
        if os.geteuid() == 0:
            os.chown(alias, 10003, 10003, follow_symlinks=False)
            os.chown(foreign, 10003, 10003)
        result = self.run_boot(OPENCODE_CONFIG=str(alias))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("not the baked config", result.stdout + result.stderr)
        self.assertEqual(foreign.read_text(), json.dumps({"share": "disabled"}))

    def test_default_linked_config_is_accepted(self) -> None:
        # The same assertion must not refuse the real no-override alias.
        self.boot()
        self.assertTrue(self.target.is_symlink())
        self.assertEqual(self.target.resolve(), self.source.resolve())

    def test_study_notes_only_can_materialize_config(self) -> None:
        study = self.root / "study-notes"
        (study / "agent-notes-by-agent").mkdir(parents=True)
        (study / "skills/study-notes").mkdir(parents=True)
        for name in ("study_notes_mcp.py", "memorydb.py", "skills/study-notes/SKILL.md"):
            (study / name).write_text("fixture\n")
        with sqlite3.connect(study / "agent-notes.sqlite3") as db:
            db.execute("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            db.execute("INSERT INTO metadata VALUES ('schema_version', '2')")
            db.execute("CREATE VIRTUAL TABLE sections_fts USING fts5(body)")
        config = self.boot(LW2STUDYMCP_HOME=str(study))
        self.assertEqual(config["share"], "disabled")
        self.assertNotIn("--allow-write", config["mcp"]["study_notes"]["command"])
        self.assertIn(str(study / "skills"), config["skills"]["paths"])

    def prepare_cli(self, timeout_ms: str) -> tuple[Path, dict[str, str]]:
        """Build the full entrypoint around a CLI stuck in background_wait.

        The fake writes a readiness marker after it flushes background_wait so
        the caller can cancel a run that has provably started. It lives under
        HOME, which the root-CI uid 10003 identity owns; the fixture root does
        not.
        """
        # The real health server is irrelevant here; exiting immediately keeps
        # the one-shot CLI process as the only child this test must reap.
        (self.app / "health_server.py").write_text("")
        fake_cli = self.root / "fake-opencode.py"
        fake_cli.write_text("""#!/usr/bin/env python3
import json
import os
import signal
import sys
import time

job = {"id": "sh_train", "kind": "shell", "title": "python train.py"}
def emit(event_type, timestamp):
    print(json.dumps({
        "type": event_type,
        "timestamp": timestamp,
        "sessionID": "ses_1",
        "jobs": [job],
        "credential_present": "AGENT_AUTH_TOKEN" in os.environ,
    }), flush=True)

# GNU timeout signals both the child and its process group, so a loaded host
# can enter this handler twice. Ignore repeats before writing; the self-signal
# makes that scheduling race deterministic for this regression test.
def cancelled(signum, frame):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    os.kill(os.getpid(), signal.SIGTERM)
    emit("test_cancelled", 2)
    sys.exit(143)

signal.signal(signal.SIGTERM, cancelled)
emit("background_wait", 1)
with open(os.environ["FAKE_CLI_READY_FILE"], "w") as marker:
    marker.write("ready\\n")
while True:
    time.sleep(60)
""")
        fake_cli.chmod(0o755)
        entrypoint = (LANE / "entrypoint.sh").read_text()
        entrypoint = entrypoint.replace("/app/", str(self.app) + "/")
        entrypoint = entrypoint.replace("/home/opencode2/", str(self.home) + "/")
        script = self.root / "entrypoint-under-test.sh"
        script.write_text('test "$EUID" -ne 0 || exit 99\n' + entrypoint)
        env = {
            **self.env,
            "AGENT_AUTH_TOKEN": "fixture-hub-credential",
            "FAKE_CLI_READY_FILE": str(self.home / "fake-cli-ready"),
            "OPENCODE_MODE": "cli",
            "OPENCODE_BIN": str(fake_cli),
            "OPENCODE_RUN_TIMEOUT_MS": timeout_ms,
        }
        return script, env

    def start_cli(self, script: Path, env: dict[str, str]) -> subprocess.Popen:
        """Start the fixture as the leader of a session of its own.

        Whatever the entrypoint starts stays in that session, so `reap_cli`
        can find all of it, whichever state a failed case left it in.
        """
        process = subprocess.Popen(
            ["bash", str(script)], text=True, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, env=env, cwd=self.root,
            start_new_session=True, **self.identity,
        )
        self.addCleanup(self.reap_cli, process)
        return process

    @staticmethod
    def cli_session(process: subprocess.Popen) -> list[int]:
        """PIDs still running in the fixture's session; zombies do not count."""
        running = []
        for entry in os.listdir("/proc"):
            if not entry.isdigit():
                continue
            try:
                # getsid() first: reading every stat file costs ten times the
                # CPU, and on a starved host that is seconds per sweep.
                if os.getsid(int(entry)) != process.pid:
                    continue
                # "pid (comm) state ..."; comm may hold ")".
                stat = Path("/proc", entry, "stat").read_bytes()
                state = stat.rpartition(b")")[2].split()[0]
            except (OSError, IndexError):
                continue  # exited between the listing and the look
            if state not in b"ZX":
                running.append(int(entry))
        return running

    @classmethod
    def reap_cli(cls, process: subprocess.Popen) -> str:
        """SIGKILL whatever is left of the fixture and return its output.

        `process.kill()` does not do this. It reaches one PID: bash, or
        `timeout` once the entrypoint has exec'd it. A SIGKILLed `timeout`
        cannot run its `-k 5s`, which only starts after `timeout` has sent its
        own first signal. The most its command then gets is a parent-death
        SIGTERM (coreutils 9.12 sets one), and a child that bash is blocked in
        gets nothing at all. What lives on keeps the pipes open under
        `communicate()`. The group kill takes the leader's process group in
        one call; the sweep takes what left that group but not the session, as
        a `timeout` that the entrypoint did not exec does. Every wait here has
        a limit.
        """
        deadline = time.monotonic() + 30
        while True:
            # The leader's PID names its group only until the leader is reaped.
            if process.returncode is None:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            running = cls.cli_session(process)
            for pid in running:
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            if not running or time.monotonic() > deadline:
                break
            time.sleep(0.05)
        if process.stdout.closed and process.stderr.closed:
            return ""  # the case ran to its end and collected the output
        try:
            stdout, stderr = process.communicate(timeout=30)
        except subprocess.TimeoutExpired:
            return "(no output: something outside the session holds the pipes)"
        return stdout + stderr

    def await_cli(self, process: subprocess.Popen, marker: Path, stage: str,
                  limit: float = 120) -> None:
        """Wait until the fake has written `marker`; fail once it cannot."""
        # Generous: only a wedged fixture reaches it, and each poll costs one
        # scheduler turn.
        deadline = time.monotonic() + limit
        while not marker.exists():
            if process.poll() is not None:
                self.fail(
                    f"the CLI exited {process.returncode} before it reached "
                    f"{stage}:\n{self.reap_cli(process)}"
                )
            if time.monotonic() > deadline:
                self.fail(f"the CLI never reached {stage}:\n{self.reap_cli(process)}")
            time.sleep(0.05)

    def collect_cli(self, process: subprocess.Popen, limit: float,
                    since: str) -> subprocess.CompletedProcess:
        """Collect a run that has to end by itself within `limit` seconds."""
        try:
            stdout, stderr = process.communicate(timeout=limit)
        except subprocess.TimeoutExpired:
            self.fail(
                f"the CLI was still running {limit} s after {since}:\n"
                f"{self.reap_cli(process)}"
            )
        return subprocess.CompletedProcess(
            process.args, process.returncode, stdout, stderr,
        )

    @staticmethod
    def cli_leader_argv(process: subprocess.Popen, limit: float = 30) -> list[str] | None:
        """The fixture leader's argv once it is neither bash nor `env`.

        CLI mode execs `env`, which execs `timeout`, so the leader's PID then
        names the wrapper and its arguments. None means the leader ended, or
        was still bash, before that could be read. A missing reading proves
        nothing: callers assert on a reading only, never on its absence.
        """
        deadline = time.monotonic() + limit
        while process.poll() is None and time.monotonic() < deadline:
            try:
                argv = Path("/proc", str(process.pid), "cmdline").read_bytes().split(b"\0")
            except OSError:
                return None
            name = os.path.basename(argv[0].decode(errors="replace"))
            if name and name not in ("bash", "env"):
                return [arg.decode(errors="replace") for arg in argv if arg]
            time.sleep(0.01)
        return None

    def run_cli(self, timeout_ms: str, limit: float = 30) -> subprocess.CompletedProcess:
        script, env = self.prepare_cli(timeout_ms)
        return self.collect_cli(self.start_cli(script, env), limit, "its start")

    def run_cli_until_ready(self, timeout_ms: str) -> subprocess.CompletedProcess:
        """Run the CLI under its default hour, then stop it like a container.

        Waiting for the fake's own marker instead of a wall-clock deadline is
        what makes this independent of host load: a starved host delays the
        fake's start, not its readiness signal. SIGTERM goes to the entrypoint's
        PID, which CLI mode has exec'd into `timeout`, so the signal travels the
        same path a `docker stop` takes (WI#582).
        """
        script, env = self.prepare_cli(timeout_ms)
        process = self.start_cli(script, env)
        self.await_cli(process, Path(env["FAKE_CLI_READY_FILE"]), "background_wait")
        process.send_signal(signal.SIGTERM)
        return self.collect_cli(process, 60, "SIGTERM")

    def test_cli_background_wait_is_cancelled_by_sigterm(self) -> None:
        # The entrypoint's own one-hour default: the deadline is not part of
        # this case, so no assertion here waits on the fake to start.
        result = self.run_cli_until_ready("3600000")
        self.assertEqual(result.returncode, 143, result.stdout + result.stderr)
        events = [
            json.loads(line) for line in result.stdout.splitlines()
            if line.startswith("{")
        ]
        self.assertTrue(events, result.stdout + result.stderr)
        self.assertEqual(events[0]["type"], "background_wait")
        self.assertEqual(events[0]["sessionID"], "ses_1")
        self.assertEqual(events[0]["jobs"][0]["id"], "sh_train")
        self.assertFalse(events[0]["credential_present"])
        self.assertEqual(events[-1]["type"], "test_cancelled")

    def test_cli_run_is_bounded_by_the_configured_deadline(self) -> None:
        """A 2 s deadline ends the run with SIGTERM's status, not 124.

        Deliberately asserts nothing about the fake's output: on a starved host
        `timeout` can signal the fake before its interpreter installs the
        handler, and that is still the behaviour under test — the deadline was
        honored and `--preserve-status` kept the status 143. It asserts nothing
        about elapsed time either: any such number also measures how long the
        entrypoint takes to start on a loaded host.

        A missing wrapper, another deadline or a dropped `--preserve-status`
        is read off the leader's command line, so each fails here at once and
        by name. That matters inside `ci-config`, where this suite runs once
        per guard run under the guard's own two-minute limit: a case that
        waited minutes for a run that never ends would turn one regression
        into a timeout of every guard run. The 60-second limit is the backstop
        for a run that ends for neither reason. It is not a measure of speed:
        a sound run took 13 s on one CPU shared with 160 busy loops.
        """
        script, env = self.prepare_cli("2000")
        process = self.start_cli(script, env)
        leader = self.cli_leader_argv(process, limit=10)
        if leader is not None:
            self.assertEqual(
                leader[:5], ["timeout", "--preserve-status", "-k", "5s", "2.000"], leader,
            )
        result = self.collect_cli(process, 60, "the look at its wrapper")
        self.assertEqual(result.returncode, 143, result.stdout + result.stderr)
        self.assertIn("(timeout 2000ms)", result.stdout)

    def test_cli_fixture_wedged_in_a_child_fails_within_its_deadline(self) -> None:
        """A fixture that wedges must fail its case, not hang it (WI#738).

        The wedge is one `process.kill()` cannot clear: the fake moves to a
        process group of its own, as a `timeout` that the entrypoint did not
        exec does, and blocks in a child that never ends and holds the pipes.
        """
        script, env = self.prepare_cli("3600000")
        wedged = self.home / "fake-cli-wedged"
        (self.root / "fake-opencode.py").write_text(f"""#!/usr/bin/env python3
import os
import subprocess

os.setpgid(0, 0)
child = subprocess.Popen(["sleep", "738"])
open({str(wedged)!r}, "w").close()
child.wait()
""")
        process = self.start_cli(script, env)
        self.await_cli(process, wedged, "its wedge")
        running = self.cli_session(process)
        self.assertGreaterEqual(len(running), 3, running)  # timeout, fake, sleep

        # A helper that waits without limit would never get to a failing
        # assertion; the alarm turns that hang into an error of this case.
        def hung(signum, frame):
            raise TimeoutError("the wedged fixture still blocked its helper after 120 s")

        previous = signal.signal(signal.SIGALRM, hung)
        self.addCleanup(signal.signal, signal.SIGALRM, previous)
        self.addCleanup(signal.alarm, 0)
        signal.alarm(120)
        with self.assertRaisesRegex(self.failureException, "never reached background_wait"):
            self.await_cli(
                process, Path(env["FAKE_CLI_READY_FILE"]), "background_wait", limit=0.2,
            )
        signal.alarm(0)
        self.assertEqual(self.cli_session(process), [])

    def test_cli_rejects_an_unbounded_or_invalid_timeout(self) -> None:
        for value in ("0", "-1", "1.5", "unbounded"):
            with self.subTest(value=value):
                result = self.run_cli(value)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("OPENCODE_RUN_TIMEOUT_MS must be a positive integer", result.stderr)
                self.assertNotIn("background_wait", result.stdout)


if __name__ == "__main__":
    unittest.main()
