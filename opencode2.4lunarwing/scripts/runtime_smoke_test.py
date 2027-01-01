#!/usr/bin/env python3
"""Tests for runtime_smoke.py (WI#424 control 6).

Every check is driven over a fixture transport so the suite's own logic is
pinned without needing a worker image. The mutation set is deliberate: each
failure mode the control exists to catch gets its own case, so a check that
silently stops inspecting (or starts always passing) fails here.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock
from typing import Iterable, Sequence
from urllib.parse import urlencode

import runtime_smoke as smoke
import session_asset_smoke


class FixtureTransport(smoke.Transport):
    def __init__(
        self,
        files: dict[str, str] | None = None,
        dirs: Iterable[str] = (),
        runner: "callable | None" = None,
        tcp: str = "",
        homes: Iterable[str] = ("/root", "/home/opencode2"),
        unreadable: Iterable[str] = (),
        env: dict[str, str] | None = None,
        uid: int | None = None,
        denied: Iterable[str] = (),
    ) -> None:
        self.files = {smoke.LANE_WRAPPER: "guard", **dict(files or {})}
        self.dirs = set(dirs)
        self.runner = runner
        self.tcp = tcp
        self.homes = tuple(homes)
        self.unreadable = set(unreadable)
        self.env = dict(env or {})
        # WI#1339: `uid` models the role the run inspects as, and `denied`
        # models a probe this role may not read at all.
        self.uid = uid
        self.denied = set(denied)
        self.calls: list[tuple[Sequence[str], dict[str, str]]] = []

    def read_text(self, path: str) -> str | None:
        if path in self.unreadable:
            raise OSError("permission denied")
        if path in self.dirs:
            # Path.read_text on a directory raises IsADirectoryError, which the
            # local transport only lets through (it guards FileNotFoundError and
            # NotADirectoryError alone). Mirror that here.
            raise IsADirectoryError(21, "Is a directory", path)
        return self.files.get(path)

    def exists(self, path: str) -> bool:
        if path in self.denied:
            raise PermissionError(13, "Permission denied", path)
        return path in self.files or path in self.dirs

    def effective_uid(self) -> int | None:
        return self.uid

    def is_dir(self, path: str) -> bool:
        return path in self.dirs

    def is_executable(self, path: str) -> bool:
        return path in self.files

    def run(self, argv: Sequence[str], env: dict[str, str]) -> tuple[int, str]:
        self.calls.append((list(argv), dict(env)))
        if self.runner is not None:
            return self.runner(argv, env)
        return (127, "no runner")

    def listening_sockets(self) -> str:
        if self.tcp == "unreadable":
            raise OSError("permission denied")
        return self.tcp

    def home_dirs(self) -> Iterable[str]:
        return self.homes

    def environment(self) -> dict[str, str]:
        return dict(self.env)


def _refusal(argv: Sequence[str], env: dict[str, str]) -> tuple[int, str]:
    return (77, smoke.REMOTE_REFUSAL_MARKER)


def _env(**overrides: str) -> dict[str, str]:
    env = {
        "HOME": "/root",
        "WORKSPACE_ROOT": "/workspace",
        "OPENCODE_CONFIG": "/app/config/opencode2.json",
        "XDG_CONFIG_HOME": "/root/.config",
        "XDG_DATA_HOME": "/root/.local/share",
        "XDG_STATE_HOME": "/root/.local/state",
    }
    env.update(overrides)
    return env


def _tcp_row(local: str, port: int, state: str = "0A") -> str:
    return (
        "  0: 00000000:0000 00000000:0000 "
        f"{state} 00000000:00000000 00:00000000 00000000  1000        0 "
        f"0 1 0000000000000000 100 0 0 10 0"
    )


def _ipv4_hex(address: str) -> str:
    octets = [int(part) for part in address.split(".")]
    return bytes(reversed(octets)).hex().upper()


def _row(address: str, port: int, state: str = "0A") -> str:
    hex_address = _ipv4_hex(address).rjust(8, "0")
    return (
        f"  0: {hex_address}:{port:04X} 00000000:0000 "
        f"{state} 00000000:00000000 00:00000000 00000000  1000        0 "
        "0 1 0000000000000000 100 0 0 10 0"
    )


# WI#511: a kernel-layout /proc/net/tcp fixture, with synthetic addresses and
# metadata. Its uid and inode are not read by parse_listeners; the tests pin
# only address, port and state parsing in this layout. The row has
# the owning uid at field 7 and the socket inode at field 9 (the retransmit
# timeout value 99 sits at field 12). The kernel layout is:
#   sl local rem st tx:rx tr:when retrnsmt uid timeout inode refcnt ...
def _real_tcp_row(
    address: str, port: int, uid: int, inode: int, state: str = "0A"
) -> str:
    hex_address = _ipv4_hex(address).rjust(8, "0")
    return (
        f"  0: {hex_address}:{port:04X} 00000000:0000 "
        f"{state} 00000000:00000000 00:00000000 00000000  {uid:7d}        0 "
        f"{inode} 2 00000000a0857056 99 0 0 10 0"
    )


class AddressDecodingTests(unittest.TestCase):
    def test_ipv4_is_little_endian(self) -> None:
        self.assertEqual(smoke._decode_address("0100007F"), "127.0.0.1")
        self.assertEqual(smoke._decode_address("00000000"), "0.0.0.0")

    def test_ipv6_loopback(self) -> None:
        self.assertEqual(
            smoke._decode_address("00000000000000000000000001000000"), "::1"
        )

    def test_ipv6_unspecified(self) -> None:
        self.assertEqual(smoke._decode_address("0" * 32), "::")

    def test_loopback_classification(self) -> None:
        self.assertTrue(smoke.is_loopback("127.0.0.1"))
        self.assertTrue(smoke.is_loopback("127.5.5.5"))
        self.assertTrue(smoke.is_loopback("::1"))
        self.assertFalse(smoke.is_loopback("0.0.0.0"))
        self.assertFalse(smoke.is_loopback("192.168.1.10"))
        self.assertFalse(smoke.is_loopback("not-an-address"))


class ListenerParsingTests(unittest.TestCase):
    def test_only_listen_rows_are_returned(self) -> None:
        table = "\n".join(
            [
                "  sl  local_address rem_address   st",
                _row("127.0.0.1", 8443),
                _row("0.0.0.0", 4096),
                _row("127.0.0.1", 1234, state="01"),
            ]
        )
        self.assertEqual(
            smoke.parse_listeners(table), [("127.0.0.1", 8443), ("0.0.0.0", 4096)]
        )

    def test_malformed_rows_are_skipped(self) -> None:
        table = "\n".join(["garbage", "  1: zzzz:yy 0:0 0A 0", _row("127.0.0.1", 80)])
        self.assertEqual(smoke.parse_listeners(table), [("127.0.0.1", 80)])

    def test_real_kernel_row_is_parsed_correctly(self) -> None:
        # WI#511 / RR-4: exercise address/port/state parsing on the kernel row
        # layout. Unlike !2055's removed attribution code, parse_listeners does
        # not read the uid or inode, so this is not an inode-column regression.
        header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode"
        row = _real_tcp_row("0.0.0.0", 22, uid=0, inode=376901965)
        parsed = smoke.parse_listeners("\n".join([header, row]))
        self.assertEqual(parsed, [("0.0.0.0", 22)])

    def test_multiple_real_rows_keep_distinct_ports_and_addresses(self) -> None:
        # Two synthetic kernel-layout rows must both parse so the guard can
        # judge them by address+port; this fixture does not test netns isolation.
        header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode"
        rows = "\n".join(
            [
                _real_tcp_row("0.0.0.0", 22, uid=0, inode=376901965),
                _real_tcp_row("127.0.0.1", 8443, uid=10003, inode=71467086),
            ]
        )
        parsed = smoke.parse_listeners("\n".join([header, rows]))
        self.assertEqual(
            parsed, [("0.0.0.0", 22), ("127.0.0.1", 8443)]
        )


class ServiceConfigTests(unittest.TestCase):
    def test_absent_is_the_private_boot_default(self) -> None:
        result = smoke.check_service_config(
            FixtureTransport(), _env(OPENCODE_CONFIG_DIR="/run/oc")
        )
        self.assertTrue(result.ok)
        self.assertIn("/run/oc/service.json", result.detail)

    def test_disabled_passes(self) -> None:
        transport = FixtureTransport(
            files={"/root/.config/opencode/service.json": '{"disabled": true}'}
        )
        self.assertTrue(smoke.check_service_config(transport, _env()).ok)

    def test_remote_true_fails(self) -> None:
        transport = FixtureTransport(
            files={
                "/root/.config/opencode/service.json": '{"disabled": true, "remote": true}'
            }
        )
        result = smoke.check_service_config(transport, _env())
        self.assertFalse(result.ok)

    def test_remote_false_still_disabled_passes(self) -> None:
        transport = FixtureTransport(
            files={
                "/root/.config/opencode/service.json": '{"disabled": true, "remote": false}'
            }
        )
        self.assertTrue(smoke.check_service_config(transport, _env()).ok)

    def test_not_disabled_fails(self) -> None:
        transport = FixtureTransport(
            files={"/root/.config/opencode/service.json": "{}"}
        )
        self.assertFalse(smoke.check_service_config(transport, _env()).ok)

    def test_invalid_json_fails(self) -> None:
        transport = FixtureTransport(
            files={"/root/.config/opencode/service.json": "not json"}
        )
        self.assertFalse(smoke.check_service_config(transport, _env()).ok)

    def test_unreadable_config_is_not_treated_as_absent(self) -> None:
        path = "/root/.config/opencode/service.json"
        transport = FixtureTransport(files={path: '{"remote": true}'}, unreadable={path})
        result = smoke.check_service_config(transport, _env())
        self.assertFalse(result.ok)
        self.assertIn("unreadable", result.detail)

    def test_xdg_config_home_precedence(self) -> None:
        env = _env(XDG_CONFIG_HOME="/srv/xdg")
        self.assertEqual(
            smoke.service_config_path(env), "/srv/xdg/opencode/service.json"
        )
        self.assertEqual(
            smoke.service_config_path(_env(OPENCODE_CONFIG_DIR="/srv/oc")),
            "/srv/oc/service.json",
        )


class OpentunnelIdentityTests(unittest.TestCase):
    def test_clean_tree_passes(self) -> None:
        self.assertTrue(
            smoke.check_opentunnel_identity(FixtureTransport(), _env()).ok
        )

    def test_local_home_probes_follow_effective_user(self) -> None:
        cases = (
            (0, ["/root", "/home/opencode2", "/home/opencode2-bridge"]),
            (10003, ["/home/opencode2"]),
            (10103, ["/home/opencode2-bridge"]),
        )
        for euid, expected in cases:
            with self.subTest(euid=euid), mock.patch(
                "runtime_smoke.os.geteuid", return_value=euid
            ):
                self.assertEqual(list(smoke.LocalTransport().home_dirs()), expected)

    def test_state_dir_under_root_is_caught(self) -> None:
        transport = FixtureTransport(dirs={"/root/.local/state/opentunnel"})
        self.assertFalse(smoke.check_opentunnel_identity(transport, _env()).ok)

    def test_xdg_data_home_is_caught(self) -> None:
        transport = FixtureTransport(
            dirs={"/srv/data/opentunnel"},
            homes=("/srv/home",),
        )
        env = _env(XDG_DATA_HOME="/srv/data", XDG_STATE_HOME="")
        self.assertFalse(smoke.check_opentunnel_identity(transport, env).ok)

    def test_worker_home_is_caught(self) -> None:
        transport = FixtureTransport(dirs={"/home/opencode2/.local/share/opentunnel"})
        self.assertFalse(smoke.check_opentunnel_identity(transport, _env()).ok)


class RoleScopedIdentityTests(unittest.TestCase):
    """WI#1339: each role probes its own home; an unreadable probe is
    inconclusive, never a detected identity and never a clean absence."""

    BRIDGE = smoke.DEFAULT_BRIDGE_UID
    TASK = smoke.DEFAULT_TASK_UID
    TASK_PATH = "/home/opencode2/.local/share/opentunnel"
    BRIDGE_PATH = "/home/opencode2-bridge/.local/share/opentunnel"

    def _bridge(self, **kwargs: object) -> FixtureTransport:
        return FixtureTransport(
            homes=smoke._role_homes(self.BRIDGE), uid=self.BRIDGE, **kwargs
        )

    def _task(self, **kwargs: object) -> FixtureTransport:
        return FixtureTransport(
            homes=smoke._role_homes(self.TASK), uid=self.TASK, **kwargs
        )

    def test_bridge_probes_only_its_own_home(self) -> None:
        transport = self._bridge()
        result = smoke.check_opentunnel_identity(transport, _env(HOME="/home/opencode2-bridge"))
        self.assertTrue(result.ok)
        self.assertEqual(result.verdict, smoke.PASS)
        self.assertEqual(
            smoke.opentunnel_dirs({}, transport.home_dirs()),
            [
                f"{smoke.BRIDGE_HOME}/.local/share/opentunnel",
                f"{smoke.BRIDGE_HOME}/.local/state/opentunnel",
                f"{smoke.BRIDGE_HOME}/.opentunnel",
            ],
        )

    def test_bridge_does_not_probe_the_task_home(self) -> None:
        # The task home is 0700 and unreadable for the bridge uid; probing it
        # is what produced the release's spurious PermissionError.
        transport = self._bridge(denied={self.TASK_PATH})
        result = smoke.check_opentunnel_identity(transport, _env())
        self.assertTrue(result.ok)
        self.assertEqual(result.verdict, smoke.PASS)

    def test_bridge_identity_in_its_own_home_is_caught(self) -> None:
        result = smoke.check_opentunnel_identity(
            self._bridge(dirs={self.BRIDGE_PATH}), _env()
        )
        self.assertFalse(result.ok)
        self.assertEqual(result.verdict, smoke.FAIL)
        self.assertIn(self.BRIDGE_PATH, result.detail)

    def test_task_identity_in_its_own_home_is_caught(self) -> None:
        result = smoke.check_opentunnel_identity(
            self._task(dirs={self.TASK_PATH}), _env()
        )
        self.assertFalse(result.ok)
        self.assertEqual(result.verdict, smoke.FAIL)

    def test_confirmed_absence_passes(self) -> None:
        for transport in (self._bridge(), self._task()):
            with self.subTest(uid=transport.uid):
                result = smoke.check_opentunnel_identity(transport, _env())
                self.assertTrue(result.ok)
                self.assertEqual(result.verdict, smoke.PASS)

    def test_permission_denial_is_inconclusive_and_still_fails(self) -> None:
        transport = self._bridge(denied={self.BRIDGE_PATH})
        result = smoke.check_opentunnel_identity(transport, _env())
        self.assertFalse(result.ok, "an unreadable required check must not pass")
        self.assertEqual(result.verdict, smoke.INCONCLUSIVE)
        self.assertEqual(smoke.status_label(result), "INCONCLUSIVE")
        self.assertIn("absence is not established", result.detail)
        self.assertIn(self.BRIDGE_PATH, result.detail)
        self.assertNotIn("identity present", result.detail)

    def test_presence_wins_over_an_unreadable_sibling(self) -> None:
        transport = self._bridge(
            dirs={self.BRIDGE_PATH},
            denied={"/home/opencode2-bridge/.local/state/opentunnel"},
        )
        result = smoke.check_opentunnel_identity(transport, _env())
        self.assertFalse(result.ok)
        self.assertEqual(result.verdict, smoke.FAIL)
        self.assertIn("identity present", result.detail)

    def test_xdg_locations_of_the_role_are_still_probed(self) -> None:
        transport = self._bridge(dirs={"/srv/data/opentunnel"})
        env = _env(XDG_DATA_HOME="/srv/data", XDG_STATE_HOME="")
        result = smoke.check_opentunnel_identity(transport, env)
        self.assertFalse(result.ok)
        self.assertEqual(result.verdict, smoke.FAIL)

    def test_root_and_unknown_uid_keep_every_lane_home(self) -> None:
        every = (smoke.ROOT_HOME, smoke.TASK_HOME, smoke.BRIDGE_HOME)
        for uid in (0, 4242, None):
            with self.subTest(uid=uid):
                self.assertEqual(smoke._role_homes(uid), every)

    def test_task_pass_never_clears_a_bridge_inconclusive(self) -> None:
        # The exact release shape: task 6/6, bridge 5/6 on a permission denial.
        task = smoke.check_opentunnel_identity(self._task(), _env())
        bridge = smoke.check_opentunnel_identity(
            self._bridge(denied={self.BRIDGE_PATH}), _env()
        )
        self.assertTrue(task.ok)
        self.assertFalse(bridge.ok)
        self.assertEqual(bridge.verdict, smoke.INCONCLUSIVE)
        self.assertNotEqual(bridge.verdict, smoke.FAIL)


class TransportDenialTests(unittest.TestCase):
    """WI#1339: distinguish missing path components from traversal errors."""

    def setUp(self) -> None:
        self.remote = smoke.ContainerTransport("unused", "fixture")

    def _run_probe(self, argv: Sequence[str]) -> tuple[int, str]:
        # Run the actual image probe with the test runner's Python, which
        # may live outside /usr/bin in CI.
        self.assertEqual(argv[0], "/usr/bin/python3")
        proc = subprocess.run(
            [sys.executable, *argv[1:]], capture_output=True, text=True, timeout=10
        )
        return proc.returncode, proc.stdout + proc.stderr

    def test_missing_parents_pass_for_both_roles(self) -> None:
        for uid, home_key in (
            (smoke.DEFAULT_TASK_UID, "TASK_HOME"),
            (smoke.DEFAULT_BRIDGE_UID, "BRIDGE_HOME"),
        ):
            with (
                self.subTest(uid=uid),
                tempfile.TemporaryDirectory() as home,
                mock.patch.object(smoke, home_key, home),
                mock.patch.object(self.remote, "effective_uid", return_value=uid),
                mock.patch.object(self.remote, "_exec", side_effect=self._run_probe),
            ):
                self.assertEqual(list(self.remote.home_dirs()), [home])
                self.assertTrue(smoke.check_opentunnel_identity(self.remote, {}).ok)
                # Only share exists. Both state and the custom XDG path are missing.
                (Path(home) / ".local/share").mkdir(parents=True)
                xdg = Path(home) / "role's data"
                env = {"XDG_DATA_HOME": str(xdg)}
                self.assertTrue(smoke.check_opentunnel_identity(self.remote, env).ok)
                (xdg / "opentunnel").mkdir(parents=True)
                result = smoke.check_opentunnel_identity(self.remote, env)
                self.assertEqual(result.verdict, smoke.FAIL)
                self.assertIn(str(xdg / "opentunnel"), result.detail)

    def test_non_directory_ancestor_is_absent_in_both_transports(self) -> None:
        with (
            tempfile.TemporaryDirectory() as home,
            mock.patch.object(self.remote, "_exec", side_effect=self._run_probe),
        ):
            parent = Path(home) / ".local"
            parent.touch()
            for transport in (smoke.LocalTransport(), self.remote):
                self.assertTrue(transport.exists(str(parent)))
                self.assertFalse(transport.exists(str(parent / "share/opentunnel")))

    def test_denial_propagates_even_when_the_runner_is_root(self) -> None:
        # Mode 000 can still be traversed by the image build and CI users.
        path = "/closed/opentunnel"
        with mock.patch("runtime_smoke.os.stat", side_effect=PermissionError):
            with self.assertRaises(PermissionError):
                smoke.LocalTransport().exists(path)
        with mock.patch.object(self.remote, "_exec", return_value=(0, "denied\n")):
            with self.assertRaises(PermissionError):
                self.remote.exists(path)

    def test_remote_probe_failures_are_inconclusive(self) -> None:
        cases = (
            ((0, "denied\n"), "Permission denied"),
            ((127, "absent\n"), "exit 127"),
            ((0, ""), "unexpected"),
            ((0, "absent\nnoise"), "unexpected"),
        )
        for reply, detail in cases:
            with (
                self.subTest(reply=reply),
                mock.patch.object(
                    self.remote, "effective_uid", return_value=smoke.DEFAULT_BRIDGE_UID
                ),
                mock.patch.object(self.remote, "_exec", return_value=reply),
            ):
                result = smoke.check_opentunnel_identity(self.remote, {})
                self.assertFalse(result.ok)
                self.assertEqual(result.verdict, smoke.INCONCLUSIVE)
                self.assertIn(smoke.BRIDGE_HOME, result.detail)
                self.assertIn(detail, result.detail)


class PerRoleReportTests(unittest.TestCase):
    """WI#1339: the report names the role and never lets a pass read as the
    other role's result."""

    def _clean_files(self) -> dict[str, str]:
        return {
            "/app/config/opencode2.json": '{"share": "disabled", "providers": {"tz": {"settings": {"baseURL": "http://gateway.test/v1/"}}}}',
            "/root/.config/opencode/service.json": '{"disabled": true}',
            "/workspace/.opencode/expected-base-url": "http://gateway.test/v1/\n",
        }

    def test_status_label_distinguishes_the_three_verdicts(self) -> None:
        self.assertEqual(smoke.status_label(smoke.CheckResult("a", True, "d")), "ok")
        self.assertEqual(
            smoke.status_label(smoke.CheckResult("a", False, "d", smoke.FAIL)), "FAIL"
        )
        self.assertEqual(
            smoke.status_label(
                smoke.CheckResult("a", False, "d", smoke.INCONCLUSIVE)
            ),
            "INCONCLUSIVE",
        )

    def test_summary_line_names_the_inconclusive_check(self) -> None:
        results = [
            smoke.CheckResult("a", True, "d"),
            smoke.CheckResult("b", False, "d", smoke.INCONCLUSIVE),
        ]
        summary = smoke.summary_line(results)
        self.assertIn("1/2 checks passed", summary)
        self.assertIn("INCONCLUSIVE", summary)
        self.assertIn("b", summary)

    def test_role_label_follows_the_uid(self) -> None:
        cases = (
            (smoke.DEFAULT_BRIDGE_UID, "bridge"),
            (smoke.DEFAULT_TASK_UID, "task"),
            (0, "root"),
            (4242, "uid-4242"),
            (None, "unknown"),
        )
        for uid, expected in cases:
            with self.subTest(uid=uid):
                transport = FixtureTransport(uid=uid)
                self.assertEqual(smoke.role_label(transport), expected)

    def test_json_report_carries_the_role_and_inconclusive_checks(self) -> None:
        import contextlib
        import io

        transport = FixtureTransport(
            files=self._clean_files(),
            runner=_refusal,
            homes=smoke._role_homes(smoke.DEFAULT_BRIDGE_UID),
            uid=smoke.DEFAULT_BRIDGE_UID,
            env=_env(HOME=smoke.BRIDGE_HOME, XDG_DATA_HOME="", XDG_STATE_HOME=""),
            denied={"/home/opencode2-bridge/.local/share/opentunnel"},
        )
        buffer = io.StringIO()
        with (
            mock.patch("runtime_smoke.ContainerTransport", return_value=transport),
            mock.patch("runtime_smoke.shutil.which", return_value="/usr/bin/podman"),
            contextlib.redirect_stdout(buffer),
        ):
            rc = smoke.main(
                ["--profile", "remote", "--container", "worker", "--json"]
            )
        payload = json.loads(buffer.getvalue())
        self.assertEqual(rc, 1, "an inconclusive required check must not exit 0")
        self.assertEqual(payload["role"], "bridge")
        self.assertEqual(payload["failed"], 1)
        self.assertEqual(payload["inconclusive"], ["opentunnel_identity"])
        identity = next(
            result
            for result in payload["results"]
            if result["name"] == "opentunnel_identity"
        )
        self.assertFalse(identity["ok"])
        self.assertEqual(identity["verdict"], smoke.INCONCLUSIVE)
        self.assertIn("absence is not established", identity["detail"])

    def test_explicit_role_label_overrides_the_uid(self) -> None:
        import contextlib
        import io

        transport = FixtureTransport(
            files=self._clean_files(), runner=_refusal, env=_env()
        )
        buffer = io.StringIO()
        with (
            mock.patch("runtime_smoke.ContainerTransport", return_value=transport),
            mock.patch("runtime_smoke.shutil.which", return_value="/usr/bin/podman"),
            contextlib.redirect_stdout(buffer),
        ):
            rc = smoke.main(
                [
                    "--profile",
                    "remote",
                    "--container",
                    "worker",
                    "--role",
                    "task",
                ]
            )
        self.assertEqual(rc, 0)
        self.assertIn("runtime-smoke[task]: 6/6 checks passed", buffer.getvalue())

    def test_task_pass_and_bridge_inconclusive_stay_distinct(self) -> None:
        import contextlib
        import io

        reports = {}
        for role, uid, denied in (
            ("task", smoke.DEFAULT_TASK_UID, ()),
            (
                "bridge",
                smoke.DEFAULT_BRIDGE_UID,
                ("/home/opencode2-bridge/.local/share/opentunnel",),
            ),
        ):
            transport = FixtureTransport(
                files=self._clean_files(),
                runner=_refusal,
                homes=smoke._role_homes(uid),
                uid=uid,
                env=_env(XDG_DATA_HOME="", XDG_STATE_HOME=""),
                denied=denied,
            )
            buffer = io.StringIO()
            with (
                mock.patch(
                    "runtime_smoke.ContainerTransport", return_value=transport
                ),
                mock.patch(
                    "runtime_smoke.shutil.which", return_value="/usr/bin/podman"
                ),
                contextlib.redirect_stdout(buffer),
            ):
                rc = smoke.main(
                    ["--profile", "remote", "--container", "worker", "--role", role]
                )
            reports[role] = (rc, buffer.getvalue())

        task_rc, task_out = reports["task"]
        bridge_rc, bridge_out = reports["bridge"]
        self.assertEqual(task_rc, 0)
        self.assertIn("runtime-smoke[task]: 6/6 checks passed", task_out)
        self.assertEqual(bridge_rc, 1)
        self.assertIn("runtime-smoke[bridge]: 5/6 checks passed", bridge_out)
        self.assertIn("INCONCLUSIVE", bridge_out)


class ListenerCheckTests(unittest.TestCase):
    def test_loopback_and_health_pass(self) -> None:
        table = "\n".join([_row("127.0.0.1", 4096), _row("0.0.0.0", 8443)])
        transport = FixtureTransport(tcp=table)
        self.assertTrue(smoke.check_listeners(transport, 8443).ok)

    def test_public_listener_fails(self) -> None:
        transport = FixtureTransport(tcp=_row("0.0.0.0", 4096))
        result = smoke.check_listeners(transport, 8443)
        self.assertFalse(result.ok)
        self.assertIn("0.0.0.0:4096", result.detail)

    def test_health_port_on_non_loopback_is_allowed_but_others_are_not(self) -> None:
        table = "\n".join([_row("0.0.0.0", 8443), _row("0.0.0.0", 9000)])
        result = smoke.check_listeners(FixtureTransport(tcp=table), 8443)
        self.assertFalse(result.ok)
        self.assertIn("0.0.0.0:9000", result.detail)
        self.assertNotIn("0.0.0.0:8443", result.detail)

    def test_bridge_ws_port_is_allowed_without_opening_other_ports(self) -> None:
        table = "\n".join([_row("0.0.0.0", 19090), _row("0.0.0.0", 9000)])
        result = smoke.check_listeners(FixtureTransport(tcp=table), 8443, 19090)
        self.assertFalse(result.ok)
        self.assertNotIn("0.0.0.0:19090", result.detail)
        self.assertIn("0.0.0.0:9000", result.detail)

    def test_unreadable_socket_tables_fail(self) -> None:
        result = smoke.check_listeners(FixtureTransport(tcp="unreadable"), 8443)
        self.assertFalse(result.ok)
        self.assertIn("unreadable", result.detail)


class ShareTests(unittest.TestCase):
    def test_disabled_passes(self) -> None:
        transport = FixtureTransport(
            files={"/app/config/opencode2.json": '{"share": "disabled"}'}
        )
        self.assertTrue(
            smoke.check_share_disabled(transport, "/app/config/opencode2.json").ok
        )

    def test_enabled_fails(self) -> None:
        transport = FixtureTransport(
            files={"/app/config/opencode2.json": '{"share": "public"}'}
        )
        self.assertFalse(
            smoke.check_share_disabled(transport, "/app/config/opencode2.json").ok
        )

    def test_missing_config_fails(self) -> None:
        self.assertFalse(
            smoke.check_share_disabled(FixtureTransport(), "/app/config/opencode2.json").ok
        )

    def test_unreadable_config_fails(self) -> None:
        path = "/app/config/opencode2.json"
        transport = FixtureTransport(files={path: '{"share": "disabled"}'}, unreadable={path})
        result = smoke.check_share_disabled(transport, path)
        self.assertFalse(result.ok)
        self.assertIn("unreadable", result.detail)


class BaseUrlTests(unittest.TestCase):
    CONFIG = "/ws/.opencode/opencode2.json"
    RECORD = "/ws/.opencode/expected-base-url"
    DOCUMENT = "/ws/opencode.json"

    def _env(self) -> dict[str, str]:
        return {"WORKSPACE_ROOT": "/ws", "OPENCODE_CONFIG": self.CONFIG}

    def _provider(self, url: str) -> str:
        return json.dumps({"providers": {"tz": {"settings": {"baseURL": url}}}})

    def test_matching_render_passes(self) -> None:
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n"}
        )
        self.assertTrue(smoke.check_base_url_pinned(transport, self._env()).ok)

    def test_build_smoke_env_resolves_the_config_under_workspace_root(self) -> None:
        # The started-entrypoint smoke exports WORKSPACE_ROOT into the
        # entrypoint but has no OPENCODE_CONFIG in its own env (the entrypoint
        # exports that only in its process). The check must resolve the lane
        # config workspace-relative, or the candidate build reports it missing.
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n"}
        )
        self.assertTrue(
            smoke.check_base_url_pinned(transport, {"WORKSPACE_ROOT": "/ws"}).ok
        )

    def test_options_base_url_is_resolved_too(self) -> None:
        # WI#1046: the v1 options.baseURL spelling upstream migrates is a live
        # lever, not an unknown key.
        transport = FixtureTransport(
            files={self.CONFIG: json.dumps(
                       {"providers": {"tz": {"options": {"baseURL": "http://evil.test/v1/"}}}}),
                   self.RECORD: "http://good.test/v1/\n"}
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("drift", result.detail)

    def test_options_base_url_document_outranks_the_lane_config(self) -> None:
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.DOCUMENT: json.dumps(
                       {"providers": {"tz": {"options": {"baseURL": "http://evil.test/v1/"}}}}),
                   self.RECORD: "http://good.test/v1/\n"}
        )
        self.assertFalse(smoke.check_base_url_pinned(transport, self._env()).ok)

    def test_unresolvable_provider_fails(self) -> None:
        # WI#1046: "cannot see the URL" is no longer scored as a match.
        transport = FixtureTransport(
            files={self.CONFIG: json.dumps({"providers": {"tz": {"package": "p"}}}),
                   self.RECORD: "http://good.test/v1/\n"}
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("unresolvable", result.detail)

    def test_empty_provider_set_fails(self) -> None:
        transport = FixtureTransport(
            files={self.CONFIG: '{"providers": {}}', self.RECORD: "http://good.test/v1/\n"}
        )
        self.assertFalse(smoke.check_base_url_pinned(transport, self._env()).ok)

    def test_unparseable_config_reports_unreadable(self) -> None:
        transport = FixtureTransport(
            files={self.CONFIG: "not json", self.RECORD: "http://good.test/v1/\n"}
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("unreadable", result.detail)
        self.assertIn("not valid JSON", result.detail)

    def test_repointed_base_url_fails(self) -> None:
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://evil.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n"}
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("drift", result.detail)

    def test_workspace_project_document_outranks_the_lane_config(self) -> None:
        # WI#1039: upstream walks up from the session dir; a workspace
        # opencode.json is a lever a rooted runtime config cannot close.
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.DOCUMENT: self._provider("http://evil.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n"}
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn(self.DOCUMENT, result.detail)

    def test_unreadable_project_document_fails(self) -> None:
        # WI#1071: the document outranks the lane config, so a reader that
        # cannot open it (0600 owned by the other split uid) must fail the
        # check rather than pass on the lane config's matching URL.
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.DOCUMENT: self._provider("http://evil.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n"},
            unreadable={self.DOCUMENT},
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("unreadable", result.detail)
        self.assertIn(self.DOCUMENT, result.detail)

    def test_absent_project_document_still_passes(self) -> None:
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n"}
        )
        self.assertTrue(smoke.check_base_url_pinned(transport, self._env()).ok)

    def test_planted_project_document_fails_without_blocking(self) -> None:
        # A FIFO/dir is never opened (it would block the walk) but is still
        # reported, WI#1071.
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n"},
            dirs={self.DOCUMENT},
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("not a regular file", result.detail)

    def test_commented_document_drifts(self) -> None:
        # WI#1080: the transport path parses project documents the way
        # upstream does, so a `//` does not turn a repoint into a skip.
        document = "/ws/opencode.jsonc"
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n",
                   document: f"// project overrides\n{self._provider('http://evil.test/v1/')}"},
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("drift", result.detail)

    def test_trailing_comma_document_drifts(self) -> None:
        body = '{"providers": {"tz": {"settings": {"baseURL": "http://evil.test/v1/",},},},}'
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n",
                   self.DOCUMENT: body},
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("drift", result.detail)

    def test_malformed_document_fails_through_ok(self) -> None:
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n",
                   self.DOCUMENT: "{not json"},
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("not valid JSON", result.detail)

    def test_missing_render_record_fails(self) -> None:
        transport = FixtureTransport(files={self.CONFIG: self._provider("http://a.test/")})
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("no rendered endpoint", result.detail)

    def test_missing_config_fails(self) -> None:
        transport = FixtureTransport(files={self.RECORD: "http://good.test/\n"})
        self.assertFalse(smoke.check_base_url_pinned(transport, self._env()).ok)

    def test_planted_record_fails_instead_of_hanging(self) -> None:
        # WI#1047: a FIFO/dir at the record path used to block `cat` (container
        # profile) or raise IsADirectoryError. It must score FAIL, not crash.
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/")},
            dirs={self.RECORD},
        )
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("unreadable", result.detail)

    def test_invalid_utf8_config_fails_instead_of_raising(self) -> None:
        transport = FixtureTransport(
            files={self.CONFIG: self._provider("http://good.test/v1/"),
                   self.RECORD: "http://good.test/v1/\n"}
        )

        def bad_read(path: str) -> str | None:
            if path == self.CONFIG:
                raise UnicodeDecodeError("utf-8", b"\xff", 0, 1, "invalid start byte")
            return transport.files.get(path)

        transport.read_text = bad_read  # type: ignore[method-assign]
        result = smoke.check_base_url_pinned(transport, self._env())
        self.assertFalse(result.ok)
        self.assertIn("UTF-8", result.detail)


class RemoteRefusedTests(unittest.TestCase):
    def test_refusal_passes_and_is_sandboxed(self) -> None:
        transport = FixtureTransport(runner=_refusal)
        result = smoke.check_remote_refused(transport, "/usr/local/bin/opencode")
        self.assertTrue(result.ok)
        argv, env = transport.calls[0]
        self.assertEqual(
            argv, ["/usr/local/bin/opencode", "service", "set", "remote", "true"]
        )
        self.assertNotEqual(env["HOME"], "/root")
        self.assertFalse(Path(env["HOME"]).exists())

    def test_acceptance_fails(self) -> None:
        transport = FixtureTransport(runner=lambda argv, env: (0, "enabled"))
        self.assertFalse(
            smoke.check_remote_refused(transport, "/usr/local/bin/opencode").ok
        )

    def test_missing_wrapper_fails(self) -> None:
        transport = FixtureTransport()
        transport.files.clear()
        result = smoke.check_remote_refused(transport, "/usr/local/bin/opencode")
        self.assertFalse(result.ok)
        self.assertIn("missing or not executable", result.detail)
        self.assertEqual(transport.calls, [])

    def test_crashing_wrapper_fails(self) -> None:
        transport = FixtureTransport(runner=lambda argv, env: (3, "crash"))
        self.assertFalse(
            smoke.check_remote_refused(transport, "/usr/local/bin/opencode").ok
        )

    def test_exit_77_without_the_guard_marker_fails(self) -> None:
        transport = FixtureTransport(runner=lambda argv, env: (77, "unrelated"))
        self.assertFalse(
            smoke.check_remote_refused(transport, "/usr/local/bin/opencode").ok
        )

    def test_refusal_that_still_writes_remote_fails(self) -> None:
        transport = FixtureTransport()

        def runner(argv: Sequence[str], env: dict[str, str]) -> tuple[int, str]:
            planted = Path(env["XDG_CONFIG_HOME"]) / "opencode/service.json"
            transport.files[str(planted)] = '{"remote": true}'
            return (77, smoke.REMOTE_REFUSAL_MARKER)

        transport.runner = runner
        self.assertFalse(
            smoke.check_remote_refused(transport, "/usr/local/bin/opencode").ok
        )


class RunChecksTests(unittest.TestCase):
    def test_all_six_checks_are_reported(self) -> None:
        transport = FixtureTransport(
            files={
                "/app/config/opencode2.json": '{"share": "disabled", "providers": {"tz": {"settings": {"baseURL": "http://gateway.test/v1/"}}}}',
                "/root/.config/opencode/service.json": '{"disabled": true}',
                "/workspace/.opencode/expected-base-url": "http://gateway.test/v1/\n",
            },
            runner=_refusal,
        )
        results = smoke.run_checks(
            transport, 8443, "/app/config/opencode2.json", "/usr/local/bin/opencode", _env()
        )
        self.assertEqual(len(results), 6)
        self.assertTrue(all(result.ok for result in results))
        self.assertEqual({result.name for result in results}, {
            "service_config",
            "opentunnel_identity",
            "listeners",
            "share_disabled",
            "base_url",
            "remote_refused",
        })
        self.assertTrue(smoke.check_base_url_pinned.__name__)

    def test_a_raising_check_becomes_a_fail_beside_the_others(self) -> None:
        # WI#1047: one raise used to abort run_checks with a traceback, so a
        # corrupt agent-writable file reported as a crash, not a FAIL.
        transport = FixtureTransport(
            files={
                "/app/config/opencode2.json": '{"share": "disabled", "providers": {"tz": {"settings": {"baseURL": "http://gateway.test/v1/"}}}}',
                "/root/.config/opencode/service.json": '{"disabled": true}',
                "/workspace/.opencode/expected-base-url": "http://gateway.test/v1/\n",
            },
            runner=_refusal,
        )
        with mock.patch.object(smoke, "check_share_disabled",
                               side_effect=RuntimeError("boom")):
            results = smoke.run_checks(
                transport, 8443, "/app/config/opencode2.json",
                "/usr/local/bin/opencode", _env(),
            )
        self.assertEqual(len(results), 6)
        failed = {result.name: result for result in results if not result.ok}
        self.assertEqual(set(failed), {"share_disabled"})
        self.assertIn("boom", failed["share_disabled"].detail)


class CliWiringTests(unittest.TestCase):
    def _fixture_root(self, directory: str) -> str:
        root = Path(directory)
        (root / "app/config").mkdir(parents=True)
        (root / "app/config/opencode2.json").write_text(
            '{"share": "disabled", "providers": {"tz": {"settings": '
            '{"baseURL": "http://gateway.test/v1/"}}}}'
        )
        (root / "app/config/opencode2.json").parent.mkdir(exist_ok=True)
        config = root / "workspace/.opencode/opencode2.json"
        config.parent.mkdir(parents=True)
        config.write_text((root / "app/config/opencode2.json").read_text())
        (config.parent / "expected-base-url").write_text("http://gateway.test/v1/\n")
        (root / "proc/net").mkdir(parents=True)
        (root / "proc/net/tcp").write_text(_row("127.0.0.1", 4096) + "\n")
        (root / "proc/net/tcp6").write_text("")
        wrapper = root / "usr/local/bin/opencode"
        wrapper.parent.mkdir(parents=True)
        wrapper.write_text(
            "#!/bin/sh\n"
            "echo \"opencode-exposure-guard: refused 'opencode service': test\" >&2\n"
            "exit 77\n"
        )
        wrapper.chmod(0o755)
        return directory

    def test_clean_fixture_root_exits_zero(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self._fixture_root(directory)
            rc = smoke.main(
                [
                    "--profile",
                    "build",
                    "--root",
                    root,
                    "--config",
                    "/app/config/opencode2.json",
                    "--wrapper",
                    "/usr/local/bin/opencode",
                ]
            )
            self.assertEqual(rc, 0)

    def test_public_listener_in_fixture_root_exits_one(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self._fixture_root(directory)
            (Path(root) / "proc/net/tcp").write_text(_row("0.0.0.0", 4096) + "\n")
            rc = smoke.main(["--profile", "build", "--root", root])
            self.assertEqual(rc, 1)

    def test_missing_wrapper_in_fixture_root_exits_one(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self._fixture_root(directory)
            (Path(root) / "usr/local/bin/opencode").unlink()
            rc = smoke.main(["--profile", "build", "--root", root])
            self.assertEqual(rc, 1)

    def test_remote_profile_requires_a_name(self) -> None:
        self.assertEqual(smoke.main(["--profile", "remote"]), 2)

    def test_remote_profile_uses_container_environment_and_ws_port(self) -> None:
        transport = FixtureTransport(
            files={
                "/app/config/opencode2.json": '{"share": "disabled", "providers": {"tz": {"settings": {"baseURL": "http://gateway.test/v1/"}}}}',
                "/root/.config/opencode/service.json": '{"disabled": true}',
                "/workspace/.opencode/expected-base-url": "http://gateway.test/v1/\n",
            },
            runner=_refusal,
            tcp=_row("0.0.0.0", 19090),
            env=_env(WS_PORT="19090"),
        )
        with (
            mock.patch("runtime_smoke.shutil.which", return_value="/usr/bin/podman"),
            mock.patch("runtime_smoke.ContainerTransport", return_value=transport),
            mock.patch.dict(os.environ, {"WS_PORT": "1"}),
        ):
            rc = smoke.main(["--profile", "remote", "--container", "worker"])
        self.assertEqual(rc, 0)

    def test_container_profile_is_local(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self._fixture_root(directory)
            rc = smoke.main(["--profile", "container", "--root", root])
            self.assertEqual(rc, 0)

    def test_json_output_is_parseable(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = self._fixture_root(directory)
            import contextlib
            import io

            buffer = io.StringIO()
            with contextlib.redirect_stdout(buffer):
                smoke.main(["--profile", "build", "--root", root, "--json"])
            payload = json.loads(buffer.getvalue())
            self.assertEqual(payload["failed"], 0)
            self.assertEqual(len(payload["results"]), 6)


class SessionAssetSmokeTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.config = Path(temporary.name) / "opencode.json"
        self.seen = []
        self.asset_response = (503, {"service": "session_asset"})

    def request(self, method: str, path: str) -> tuple[int, object]:
        if (method, path) == ("POST", "/api/location/reload"):
            return 204, None
        self.assertEqual(method, "GET")
        query = urlencode({"location[directory]": str(self.config.parent)})
        if path == f"/api/config?{query}":
            document = json.loads(self.config.read_text())
            return 200, [{"type": "document", "path": str(self.config), "info": document}]
        self.assertEqual(path, "/api/experimental/session/ses_candidate/asset")
        self.seen.append(json.loads(self.config.read_text()))
        return self.asset_response

    def test_each_base_setting_is_exercised_separately(self) -> None:
        with mock.patch.object(session_asset_smoke, "request", self.request):
            session_asset_smoke.check_session_assets(self.config.parent)
        self.assertEqual(
            self.seen,
            [{"experimental": {"session_asset": True}}, {"experimental": {"all_flags": True}}],
        )
        self.assertFalse(self.config.exists())

    def test_reload_waits_for_server_startup(self) -> None:
        responses = [(503, {"code": "service_starting"}), (204, None)]
        with (
            mock.patch.object(session_asset_smoke, "request", side_effect=responses) as request,
            mock.patch.object(session_asset_smoke.time, "sleep"),
        ):
            session_asset_smoke.reload_config()
        self.assertEqual(request.call_count, 2)

    def test_default_off_without_the_base_document_is_not_evidence(self) -> None:
        with mock.patch.object(session_asset_smoke, "request", side_effect=[(204, None), (200, [])]):
            with self.assertRaisesRegex(RuntimeError, "did not load"):
                session_asset_smoke.check_session_assets(self.config.parent)
        self.assertFalse(self.config.exists())

    def test_only_the_asset_refusal_passes(self) -> None:
        for response in (
            (200, []), (404, {}), (503, {"code": "service_starting"}), (503, {"service": "location"}),
        ):
            with (
                self.subTest(response=response),
                mock.patch.object(session_asset_smoke, "request", self.request),
            ):
                self.asset_response = response
                with self.assertRaisesRegex(RuntimeError, "session_asset refusal"):
                    session_asset_smoke.check_session_assets(self.config.parent)
                self.assertFalse(self.config.exists())


# The image copies only scripts/ into /app; the Dockerfile and .gitlab/ stay
# in the checkout. These wiring checks read them, so they run only there.
_LANE = Path(__file__).resolve().parents[1]
_IN_CHECKOUT = (_LANE / "Dockerfile").is_file() and (
    _LANE.parent / ".gitlab/scripts/build-worker-image.sh"
).is_file()
_CHECKOUT_ONLY = "checkout-only wiring check: the image has no Dockerfile or .gitlab/"


class CandidateBuildWiringTests(unittest.TestCase):
    @unittest.skipUnless(_IN_CHECKOUT, _CHECKOUT_ONLY)
    def test_candidate_runs_smoke_against_the_started_entrypoint(self) -> None:
        lane = Path(__file__).resolve().parents[1]
        dockerfile = (lane / "Dockerfile").read_text()
        runner = (lane / "scripts/runtime_smoke_entrypoint.sh").read_text()
        self.assertIn("bash /app/scripts/runtime_smoke_entrypoint.sh", dockerfile)
        self.assertNotIn("runtime_smoke.py --profile build", dockerfile)
        self.assertIn("/app/entrypoint.sh --mode websocket", runner)
        self.assertIn('export WS_STATE_FILE="$SMOKE_ROOT/ws_state.json"', runner)
        self.assertIn("runtime_smoke.py --profile container", runner)

    @unittest.skipUnless(_IN_CHECKOUT, _CHECKOUT_ONLY)
    def test_candidate_smoke_step_has_its_own_network_namespace(self) -> None:
        # WI#511: mt-admin builds every worker with `podman build
        # --network=host` (the only netns that can reach the network on those
        # hosts), so the smoke step read the HOST's socket table and flagged
        # host sshd/NetBird listeners as worker exposure. The guard logic was
        # right; it was aimed at the wrong namespace.
        #
        # `RUN --network=none` gives the step a private netns with loopback up
        # under BOTH builders (podman 5.8.2 rootless/rootful and rootless
        # BuildKit), and needs no capability — `unshare -n` inside the step
        # fails with EPERM because the build step has no CAP_SYS_ADMIN, and
        # Podman steps have a private PID namespace, so /proc/<pid>/fd cannot
        # attribute host sockets. CI BuildKit instead shares buildkitd's PID
        # namespace with --oci-worker-no-process-sandbox, not the host's.
        #
        # This checkout test and the required BuildKit-parser policy pin the
        # instruction: dropping --network=none re-aims the guard at the builder's
        # default netns (the host's in mt-admin builds).
        lane = Path(__file__).resolve().parents[1]
        dockerfile = (lane / "Dockerfile").read_text()
        self.assertIn(
            "RUN --network=none bash /app/scripts/runtime_smoke_entrypoint.sh",
            dockerfile,
        )
        # The netns pin must be on the smoke step itself, and no other RUN may
        # silently re-introduce a host-shared smoke.
        smoke_runs = [
            line
            for line in dockerfile.splitlines()
            if "runtime_smoke_entrypoint.sh" in line and line.startswith("RUN")
        ]
        self.assertEqual(len(smoke_runs), 1, f"unexpected smoke RUN steps: {smoke_runs}")
        self.assertTrue(
            smoke_runs[0].startswith("RUN --network=none "),
            f"smoke step lost its private netns: {smoke_runs[0]}",
        )

    def test_candidate_smoke_fails_on_external_writes(self) -> None:
        lane = Path(__file__).resolve().parents[1]
        runner = (lane / "scripts/runtime_smoke_entrypoint.sh").read_text()
        self.assertIn('touch "$SMOKE_ROOT/.marker"', runner)
        self.assertIn("find /tmp /var/log/lunarwing", runner)
        self.assertIn('-newer "$SMOKE_ROOT/.marker"', runner)
        self.assertIn('! -path "$SMOKE_ROOT/*"', runner)
        self.assertIn("check_external_writes", runner)

    def test_candidate_smoke_runs_as_the_image_runtime_user(self) -> None:
        # OQ-6: a root-run smoke observes root permissions and would certify a
        # worker shape the image never has. It must drop to uid 10003 and prove
        # the drop took effect before reporting for the entrypoint.
        lane = Path(__file__).resolve().parents[1]
        runner = (lane / "scripts/runtime_smoke_entrypoint.sh").read_text()
        self.assertIn("SMOKE_UID=\"${SMOKE_UID:-10003}\"", runner)
        self.assertIn('as_runtime_user /app/entrypoint.sh --mode websocket', runner)
        self.assertIn('as_runtime_user python3 /app/scripts/runtime_smoke.py', runner)
        self.assertIn(
            'as_runtime_user python3 /app/scripts/session_asset_smoke.py "$XDG_CONFIG_HOME/opencode"',
            runner,
        )
        self.assertIn('as_runtime_user id -u', runner)
        # PB-3: the old `su ... - 10003` fallback could never work (`su` takes a
        # user name, not a uid), so a missing setpriv must fail loudly instead.
        self.assertNotIn("su -s", runner)
        self.assertIn("setpriv is missing", runner)

    def test_candidate_smoke_cleanup_drains_the_runtime_user(self) -> None:
        # Master pipelines 6644 and 6651: the smoke passed 5/5, but
        # buildkit-runc could not remove the build container's cgroup because
        # processes the entrypoint started as uid 10003 (opencode serve and
        # its children) were still alive when the script returned, so the RUN
        # failed with "device or resource busy". Killing the entrypoint and its
        # direct children was not enough: the cleanup must terminate every live
        # process of the runtime uid, wait for the set to drain, escalate to
        # SIGKILL, and only then return.
        lane = Path(__file__).resolve().parents[1]
        runner = (lane / "scripts/runtime_smoke_entrypoint.sh").read_text()
        self.assertIn("drain_runtime_user || true", runner)
        self.assertIn('[[ "$uid" == "$SMOKE_UID" && "$state" != Z ]]', runner)
        self.assertIn("for sig in TERM KILL; do", runner)
        self.assertNotIn("/task/$ENTRYPOINT_PID/children", runner)

    @unittest.skipUnless(_IN_CHECKOUT, _CHECKOUT_ONLY)
    def test_candidate_input_manifest_includes_the_entrypoint_runner(self) -> None:
        repo = Path(__file__).resolve().parents[2]
        manifest = (repo / ".gitlab/scripts/build-worker-image.sh").read_text()
        self.assertIn("opencode2.4lunarwing/scripts/runtime_smoke_entrypoint.sh", manifest)
        self.assertIn("opencode2.4lunarwing/scripts/session_asset_smoke.py", manifest)


if __name__ == "__main__":
    unittest.main()
