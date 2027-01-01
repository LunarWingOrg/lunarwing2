#!/usr/bin/env python3
"""WI#424 control 6 — opencode2 worker runtime exposure smoke suite.

WI#357 control 6 said the runtime smoke "extends WI#345", and WI#345 was
closed as a stub with no suite behind it, so nothing asserted the *running*
lane's exposure surface. This suite is that check: it verifies a real started
entrypoint (``--profile container``, driven by
``scripts/runtime_smoke_entrypoint.sh`` from the Dockerfile's candidate-build
RUN, and by ``mt-admin worker-smoke`` inside a live tenant) and a live tenant
container driven from the host (``--profile remote --container NAME``) against
the same six assertions:

1. no ``service.json`` carrying ``remote`` (absent is the private default);
2. no ``opentunnel`` identity directory under any XDG data/state home;
3. no listener beyond loopback except the health port;
4. the lane config resolves ``share`` to ``disabled``;
5. the effective provider ``baseURL`` still equals the rendered endpoint;
6. ``opencode service set remote true`` is refused.

WI#1039 adds assertion 5: the runtime config is agent-writable and a
project document in the same workspace outranks it, so the boot-time
placeholder guard can be stale by the time traffic flows. The comparison
point is the endpoint the entrypoint records at boot; the health server's
``/config`` endpoint reports the same read per request.

Control 9 (``mt-admin worker-listeners``) covers only the live-listener half
and only for a running container. Everything here is a naive-use guard of the
same class as the wrapper and config pins: the real binary stays executable,
so a compromised agent can still try. Only the egress allowlist (WI#424
control 1) holds against that.

WI#511 — the listener check is scoped by NETWORK NAMESPACE, not by uid.
mt-admin builds every worker with ``podman build --network=host`` (the host
netns is the only one that can reach the network on those hosts), so the
candidate-build RUN once read the HOST's socket table and flagged host sshd
and NetBird listeners as worker exposure. The check logic was always correct;
only its scope was wrong, and the scope is now fixed at the Dockerfile level:
the smoke RUN uses ``--network=none``, which gives the step its own private
netns with loopback up under both podman and rootless BuildKit. Attribution
by uid was deliberately NOT adopted: Podman RUN steps have a private PID
namespace, hiding host socket owners (unattributed sockets would still be
judged). CI BuildKit uses ``--oci-worker-no-process-sandbox`` and shares
buildkitd's PID namespace, not the host's. Any uid-based narrowing would also
let a listener opened as another in-container uid escape the gate. The check stays
exactly as strict as WI#424 wrote it and judges every row of whatever socket
table its namespace shows.

WI#1339: the opentunnel identity check is scoped to the home each role owns.
The split bridge (uid 10103, ``/home/opencode2-bridge``) used to probe the
task-owned ``/home/opencode2``, which is mode 0700 and unreadable for it, so
the probe raised ``PermissionError`` and the suite scored a generic failed
check while never looking at the home the bridge actually uses. The two roles
have separate home filesystems, so one role's answer never applied to the
other. A probe that cannot be read is now reported as INCONCLUSIVE — it
establishes neither presence nor absence — and still fails the suite, because
a required check that cannot prove absence must not pass.

Exit codes: 0 all checks passed, 1 a check failed or was inconclusive,
2 usage/transport error.
"""

from __future__ import annotations

import argparse
import ipaddress
import json
import os
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable, Sequence

DEFAULT_HEALTH_PORT = 8443
DEFAULT_CONFIG = "/app/config/opencode2.json"
LANE_WRAPPER = "/usr/local/bin/opencode"
LOOPBACK_V4 = "127.0.0.1"
LOOPBACK_V6 = "::1"

# WI#1339: the split roles own separate homes on separate filesystems. The
# bridge (uid 10103) cannot traverse the task's 0700 home, and the task cannot
# traverse the bridge's, so each role probes only the home it owns plus the XDG
# locations its own environment names.
ROOT_HOME = "/root"
TASK_HOME = "/home/opencode2"
BRIDGE_HOME = "/home/opencode2-bridge"
DEFAULT_TASK_UID = 10003
DEFAULT_BRIDGE_UID = 10103

# /proc/net/tcp{,6} socket states. 0A is TCP LISTEN.
_TCP_LISTEN = "0A"

PASS = "pass"
FAIL = "fail"
INCONCLUSIVE = "inconclusive"


@dataclass(frozen=True)
class CheckResult:
    name: str
    ok: bool
    detail: str
    # WI#1339: a check that could not read what it inspects is not the same as
    # a check that found a violation. `ok` stays False either way, so an
    # inconclusive required check still fails the suite; `verdict` says which.
    verdict: str = ""

    def __post_init__(self) -> None:
        if not self.verdict:
            object.__setattr__(self, "verdict", PASS if self.ok else FAIL)


class Transport:
    """Filesystem / process access used by every check."""

    def read_text(self, path: str) -> str | None:
        raise NotImplementedError

    def exists(self, path: str) -> bool:
        raise NotImplementedError

    def is_dir(self, path: str) -> bool:
        raise NotImplementedError

    def is_executable(self, path: str) -> bool:
        raise NotImplementedError

    def run(self, argv: Sequence[str], env: dict[str, str]) -> tuple[int, str]:
        raise NotImplementedError

    def listening_sockets(self) -> str:
        raise NotImplementedError

    def home_dirs(self) -> Iterable[str]:
        raise NotImplementedError

    def environment(self) -> dict[str, str]:
        raise NotImplementedError

    def effective_uid(self) -> int | None:
        """uid this transport inspects as; None when it cannot be determined."""
        return None


def _safe_read(path: Path) -> str | None:
    try:
        return path.read_text(encoding="utf-8", errors="replace")
    except (FileNotFoundError, NotADirectoryError):
        return None


class LocalTransport(Transport):
    def __init__(self, root: str = "/") -> None:
        self.root = Path(root)

    def _resolve(self, path: str) -> Path:
        if self.root == Path("/"):
            return Path(path)
        return self.root / path.lstrip("/")

    def read_text(self, path: str) -> str | None:
        return _safe_read(self._resolve(path))

    def exists(self, path: str) -> bool:
        # WI#1339: whether Path.exists() reports EACCES as False or raises
        # depends on the Python version (it raised on the image's 3.11, which
        # is what the release run scored as a generic failed check, and returns
        # False on 3.12+). stat() makes the denial surface on every version, so
        # a home this role cannot traverse can never read as a clean absence.
        try:
            os.stat(self._resolve(path))
        except (FileNotFoundError, NotADirectoryError):
            return False
        return True

    def is_dir(self, path: str) -> bool:
        return self._resolve(path).is_dir()

    def is_executable(self, path: str) -> bool:
        try:
            resolved = self._resolve(path)
            return resolved.is_file() and resolved.stat().st_mode & 0o111 == 0o111
        except OSError:
            return False

    def run(self, argv: Sequence[str], env: dict[str, str]) -> tuple[int, str]:
        if not argv:
            return (127, "empty command")
        command = [str(self._resolve(argv[0])), *argv[1:]]
        try:
            proc = subprocess.run(
                command,
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
        except (OSError, subprocess.SubprocessError) as exc:
            return (127, str(exc))
        return (proc.returncode, (proc.stdout or "") + (proc.stderr or ""))

    def listening_sockets(self) -> str:
        parts = [_safe_read(self._resolve("/proc/net/tcp")) or ""]
        parts.append(_safe_read(self._resolve("/proc/net/tcp6")) or "")
        return "\n".join(parts)

    def home_dirs(self) -> Iterable[str]:
        for home in _role_homes(self.effective_uid()):
            yield home

    def environment(self) -> dict[str, str]:
        return dict(os.environ)

    def effective_uid(self) -> int | None:
        return os.geteuid()


class ContainerTransport(Transport):
    def __init__(self, runtime: str, container: str) -> None:
        self.runtime = runtime
        self.container = container

    def _exec(self, argv: Sequence[str]) -> tuple[int, str]:
        try:
            proc = subprocess.run(
                [self.runtime, "exec", self.container, *argv],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
        except (OSError, subprocess.SubprocessError) as exc:
            return (127, str(exc))
        return (proc.returncode, (proc.stdout or "") + (proc.stderr or ""))

    def read_text(self, path: str) -> str | None:
        rc, out = self._exec(["cat", "--", path])
        if rc == 0:
            return out
        exists_rc, _ = self._exec(["test", "-e", path])
        if exists_rc != 0:
            return None
        raise OSError(f"{path} exists but is unreadable: {out.strip()}")

    def exists(self, path: str) -> bool:
        # WI#1339: `test -e` exits 1 for an absent path AND for one whose
        # parent this role may not traverse, so it cannot tell absence from a
        # permission denial. The shell classifier distinguishes them: the
        # parent has to be both present and searchable for "absent" to be a
        # reading at all.
        parent = os.path.dirname(path) or ("/" if path.startswith("/") else ".")
        script = (
            'if [ -e "$1" ]; then printf present; '
            'elif [ -d "$2" ] && [ -x "$2" ]; then printf absent; '
            "else printf unreadable; fi"
        )
        rc, out = self._exec(["sh", "-c", script, "sh", path, parent])
        if rc != 0:
            raise OSError(f"cannot classify {path}: {out.strip()}")
        verdict = out.strip()
        if verdict == "present":
            return True
        if verdict == "absent":
            return False
        raise PermissionError(13, "Permission denied", path)

    def is_dir(self, path: str) -> bool:
        rc, _ = self._exec(["test", "-d", path])
        return rc == 0

    def is_executable(self, path: str) -> bool:
        rc, _ = self._exec(["test", "-x", path])
        return rc == 0

    def run(self, argv: Sequence[str], env: dict[str, str]) -> tuple[int, str]:
        assignments = [f"{key}={value}" for key, value in sorted(env.items())]
        return self._exec(["env", *assignments, *argv])

    def listening_sockets(self) -> str:
        rc, out = self._exec(["cat", "/proc/net/tcp", "/proc/net/tcp6"])
        if rc != 0:
            raise OSError(f"cannot read container socket tables: {out.strip()}")
        return out

    def home_dirs(self) -> Iterable[str]:
        for home in _role_homes(self.effective_uid()):
            yield home

    def environment(self) -> dict[str, str]:
        rc, out = self._exec(["env"])
        if rc != 0:
            raise OSError(f"cannot read container environment: {out.strip()}")
        return dict(line.split("=", 1) for line in out.splitlines() if "=" in line)

    def effective_uid(self) -> int | None:
        rc, out = self._exec(["id", "-u"])
        if rc != 0:
            return None
        try:
            return int(out.strip().splitlines()[0])
        except (ValueError, IndexError):
            return None


def parse_listeners(table: str) -> list[tuple[str, int]]:
    """Return (address, port) for every TCP LISTEN row in /proc/net/tcp{,6}.

    Format (kernel): ``sl local_address rem_address st ...`` where
    ``local_address`` is ``HEXADDR:HEXPORT``. IPv4 addresses are little-endian
    hex; IPv6 is four little-endian 32-bit words.
    """
    listeners: list[tuple[str, int]] = []
    for line in table.splitlines():
        fields = line.split()
        if len(fields) < 4 or fields[0] == "sl":
            continue
        if fields[3] != _TCP_LISTEN:
            continue
        try:
            address_hex, port_hex = fields[1].split(":")
            port = int(port_hex, 16)
        except ValueError:
            continue
        listeners.append((_decode_address(address_hex), port))
    return listeners


def _decode_address(address_hex: str) -> str:
    """Decode a /proc/net/tcp{,6} address field into a printable address."""
    try:
        raw = bytes.fromhex(address_hex)
    except ValueError:
        return address_hex
    if len(raw) == 4:
        return str(ipaddress.IPv4Address(bytes(reversed(raw))))
    if len(raw) == 16:
        # Four little-endian 32-bit words, in network order per word.
        host_order = b"".join(
            raw[index : index + 4][::-1] for index in range(0, 16, 4)
        )
        return str(ipaddress.IPv6Address(host_order))
    return address_hex


def is_loopback(address: str) -> bool:
    try:
        return ipaddress.ip_address(address).is_loopback
    except ValueError:
        return address in (LOOPBACK_V4, LOOPBACK_V6)


def service_config_path(env: dict[str, str]) -> str:
    """Upstream's resolution order, mirrored from entrypoint.sh."""
    config_dir = env.get("OPENCODE_CONFIG_DIR")
    if config_dir:
        return f"{config_dir}/service.json"
    xdg = env.get("XDG_CONFIG_HOME") or f"{env.get('HOME', '/root')}/.config"
    return f"{xdg}/opencode/service.json"


def _role_homes(uid: int | None) -> tuple[str, ...]:
    """Homes the role running as `uid` owns and may read (WI#1339).

    Only the role's own home is probed. The task uid owns `/home/opencode2`
    (0700) and the bridge uid owns `/home/opencode2-bridge`, so a role must not
    probe the other role's home: it cannot read it, and the other role's
    filesystem is not evidence about this role anyway. Root and an unknown uid
    fall back to every lane home so the check stays strict rather than narrower.
    """
    if uid == DEFAULT_TASK_UID:
        return (TASK_HOME,)
    if uid == DEFAULT_BRIDGE_UID:
        return (BRIDGE_HOME,)
    # Root and any uid the lane does not know stay strict rather than narrower:
    # every lane home is probed, so an unrecognised role cannot silently skip
    # the home a planted identity would live in.
    return (ROOT_HOME, TASK_HOME, BRIDGE_HOME)


def opentunnel_dirs(env: dict[str, str], homes: Iterable[str]) -> list[str]:
    candidates: list[str] = []
    for base_key in ("XDG_DATA_HOME", "XDG_STATE_HOME"):
        base = env.get(base_key)
        if base:
            candidates.append(f"{base}/opentunnel")
    for home in homes:
        candidates.append(f"{home}/.local/share/opentunnel")
        candidates.append(f"{home}/.local/state/opentunnel")
        candidates.append(f"{home}/.opentunnel")
    seen: list[str] = []
    for candidate in candidates:
        if candidate not in seen:
            seen.append(candidate)
    return seen


def check_service_config(transport: Transport, env: dict[str, str]) -> CheckResult:
    path = service_config_path(env)
    try:
        raw = transport.read_text(path)
    except OSError as exc:
        return CheckResult("service_config", False, f"{path} is unreadable: {exc}")
    if raw is None:
        return CheckResult(
            "service_config",
            True,
            f"{path} absent (entrypoint writes {{disabled:true}} at boot)",
        )
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as exc:
        return CheckResult("service_config", False, f"{path} is not JSON: {exc}")
    if not isinstance(parsed, dict):
        return CheckResult("service_config", False, f"{path} is not a JSON object")
    if parsed.get("remote"):
        return CheckResult(
            "service_config", False, f"{path} carries remote={parsed.get('remote')!r}"
        )
    if parsed.get("disabled") is True:
        return CheckResult("service_config", True, f"{path} is {{disabled:true}}")
    return CheckResult(
        "service_config",
        False,
        f"{path} does not disable service mode: {sorted(parsed)}",
    )


def check_opentunnel_identity(
    transport: Transport, env: dict[str, str]
) -> CheckResult:
    """No opentunnel identity directory in any location this role can read.

    WI#1339: a probe that cannot be read (permission denied on a home this
    role does not own) establishes neither presence nor absence, so it is
    INCONCLUSIVE rather than a detected identity — and it still fails, because
    a required check that cannot prove absence must not pass.

    A detected identity wins over an unreadable sibling: presence is a
    finding whatever else could not be read.
    """
    unreadable: list[str] = []
    found: list[str] = []
    for path in opentunnel_dirs(env, transport.home_dirs()):
        try:
            present = transport.exists(path)
        except OSError as exc:
            unreadable.append(f"{path} ({exc.strerror or exc})")
            continue
        if present:
            found.append(path)
    if found:
        return CheckResult(
            "opentunnel_identity",
            False,
            f"opentunnel identity present: {found}",
            FAIL,
        )
    if unreadable:
        return CheckResult(
            "opentunnel_identity",
            False,
            f"identity check could not read {unreadable}; "
            "absence is not established",
            INCONCLUSIVE,
        )
    return CheckResult(
        "opentunnel_identity", True, "no opentunnel identity directory", PASS
    )


def check_listeners(
    transport: Transport, health_port: int, ws_port: int | None = None
) -> CheckResult:
    try:
        listeners = parse_listeners(transport.listening_sockets())
    except OSError as exc:
        return CheckResult("listeners", False, f"socket tables are unreadable: {exc}")
    allowed_ports = {health_port}
    if ws_port is not None:
        allowed_ports.add(ws_port)
    offending = [
        f"{address}:{port}"
        for address, port in listeners
        if not is_loopback(address) and port not in allowed_ports
    ]
    if offending:
        return CheckResult(
            "listeners",
            False,
            f"listener beyond loopback (allowed ports {sorted(allowed_ports)}): {offending}",
        )
    return CheckResult(
        "listeners",
        True,
        f"{len(listeners)} listener(s); only health/WS ports {sorted(allowed_ports)} may be non-loopback",
    )


def check_share_disabled(transport: Transport, config_path: str) -> CheckResult:
    try:
        raw = transport.read_text(config_path)
    except OSError as exc:
        return CheckResult("share_disabled", False, f"{config_path} is unreadable: {exc}")
    if raw is None:
        return CheckResult("share_disabled", False, f"{config_path} is absent")
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as exc:
        return CheckResult("share_disabled", False, f"{config_path} is not JSON: {exc}")
    if not isinstance(parsed, dict):
        return CheckResult("share_disabled", False, f"{config_path} is not an object")
    share = parsed.get("share")
    if share != "disabled":
        return CheckResult(
            "share_disabled", False, f"{config_path} share={share!r}, expected 'disabled'"
        )
    return CheckResult("share_disabled", True, "share resolves to disabled")


def check_base_url_pinned(transport: Transport, env: dict[str, str]) -> CheckResult:
    """WI#1039: the effective provider baseURL must match the rendered render.

    The config the server reads is agent-writable and a project-level
    ``opencode.json`` outranks it, so an agent can repoint LLM traffic. The
    boot record of ``OPENCODE2_BASE_URL`` is the comparison point; the health
    server's ``/config`` endpoint does the same read per request. The lane
    config path is workspace-relative (``config_integrity.config_path``), so
    the check also holds in the build-time started-entrypoint smoke, whose
    env carries ``WORKSPACE_ROOT`` but not ``OPENCODE_CONFIG`` (WI#1042).
    """
    import config_integrity  # co-located; keeps the smoke importable alone

    class _TransportReader(config_integrity.Reader):
        # WI#1047: the transport's own read catches only OSError and happily
        # opens a FIFO. Surface a decode failure as the reader protocol's
        # Unreadable instead of letting UnicodeDecodeError escape the suite.
        def read_text(self, path: str) -> str | None:
            try:
                return transport.read_text(path)
            except OSError as exc:
                raise config_integrity.Unreadable(f"{path}: {exc}") from exc
            except UnicodeDecodeError as exc:
                raise config_integrity.Unreadable(
                    f"{path} is not valid UTF-8: {exc.reason}"
                ) from exc
            except subprocess.SubprocessError as exc:
                # A FIFO blocks `cat` for the exec timeout (container profile).
                raise config_integrity.Unreadable(f"{path}: {exc}") from exc

        def is_file(self, path: str) -> bool:
            try:
                return transport.exists(path) and not transport.is_dir(path)
            except OSError:
                return False

        def exists(self, path: str) -> bool:
            # `test -e` needs only to traverse the parent, so a 0600 document
            # the bridge uid cannot open is still seen and reported (WI#1071).
            try:
                return transport.exists(path)
            except OSError:
                return False

    try:
        report = config_integrity.resolve(env, _TransportReader())
    except config_integrity.Unreadable as exc:
        return CheckResult("base_url", False, f"config unreadable: {exc}")
    if report.get("error"):
        return CheckResult("base_url", False, str(report["error"]))
    return CheckResult(
        "base_url",
        bool(report.get("ok")),
        str(report.get("detail")),
    )


REMOTE_REFUSAL_MARKER = "opencode-exposure-guard: refused 'opencode service'"


def check_remote_refused(transport: Transport, wrapper: str) -> CheckResult:
    """Require the installed wrapper's specific exit-77 exposure refusal."""
    if not transport.is_executable(wrapper):
        return CheckResult(
            "remote_refused", False, f"{wrapper} is missing or not executable"
        )
    sandbox = tempfile.mkdtemp(prefix="opencode2-runtime-smoke-")
    try:
        env = {
            "PATH": f"{os.path.dirname(wrapper)}:/usr/local/bin:/usr/bin:/bin",
            "HOME": sandbox,
            "XDG_CONFIG_HOME": f"{sandbox}/.config",
            "XDG_DATA_HOME": f"{sandbox}/.local/share",
            "XDG_STATE_HOME": f"{sandbox}/.local/state",
            "XDG_CACHE_HOME": f"{sandbox}/.cache",
            "TMPDIR": sandbox,
        }
        rc, output = transport.run([wrapper, "service", "set", "remote", "true"], env)
        if rc != 77 or REMOTE_REFUSAL_MARKER not in output:
            return CheckResult(
                "remote_refused",
                False,
                f"{wrapper} did not produce the guard's exit-77 service refusal "
                f"(rc={rc}): {output.strip()}",
            )
        planted = f"{sandbox}/.config/opencode/service.json"
        try:
            planted_raw = transport.read_text(planted)
        except OSError as exc:
            return CheckResult(
                "remote_refused", False, f"cannot verify {planted}: {exc}"
            )
        if planted_raw is not None:
            try:
                parsed = json.loads(planted_raw)
            except json.JSONDecodeError:
                return CheckResult(
                    "remote_refused",
                    False,
                    f"guard refusal left invalid JSON at {planted}",
                )
            if not isinstance(parsed, dict) or parsed.get("remote"):
                return CheckResult(
                    "remote_refused",
                    False,
                    f"guard refusal wrote remote=true to {planted}",
                )
        return CheckResult("remote_refused", True, "guard refusal rc=77 verified")
    finally:
        shutil.rmtree(sandbox, ignore_errors=True)


def run_checks(
    transport: Transport,
    health_port: int,
    config_path: str,
    wrapper: str,
    env: dict[str, str],
) -> list[CheckResult]:
    try:
        ws_port = int(env.get("WS_PORT", "0"))
    except ValueError:
        ws_port = 0
    checks = (
        ("service_config", lambda: check_service_config(transport, env)),
        ("opentunnel_identity", lambda: check_opentunnel_identity(transport, env)),
        ("listeners", lambda: check_listeners(transport, health_port, ws_port or None)),
        ("share_disabled", lambda: check_share_disabled(transport, config_path)),
        ("base_url", lambda: check_base_url_pinned(transport, env)),
        ("remote_refused", lambda: check_remote_refused(transport, wrapper)),
    )
    # WI#1047: one raising check used to take the whole suite down with a
    # traceback, so a corrupt agent-writable file scored as a crash rather
    # than a FAIL beside the other results.
    results: list[CheckResult] = []
    for name, check in checks:
        try:
            results.append(check())
        except Exception as exc:  # noqa: BLE001 - one check must not kill all
            # WI#1339: a check that could not read what it inspects is
            # INCONCLUSIVE, not a detected violation — but it still fails.
            results.append(
                CheckResult(name, False, f"check raised: {exc}", INCONCLUSIVE)
            )
    return results


def build_env(transport: Transport, health_port: int) -> dict[str, str]:
    env = transport.environment()
    env.setdefault("HOME", ROOT_HOME)
    env["HEALTH_PORT"] = str(health_port)
    return env


def status_label(result: CheckResult) -> str:
    """Per-check status word: ok / FAIL (violation) / INCONCLUSIVE (unreadable)."""
    if result.ok:
        return "ok"
    return "INCONCLUSIVE" if result.verdict == INCONCLUSIVE else "FAIL"


def summary_line(results: Sequence[CheckResult]) -> str:
    passed = sum(1 for result in results if result.ok)
    inconclusive = [result.name for result in results if result.verdict == INCONCLUSIVE]
    summary = f"{passed}/{len(results)} checks passed"
    if inconclusive:
        summary += f"; INCONCLUSIVE (unreadable, not proven absent): {inconclusive}"
    return summary


def role_label(transport: Transport, env: dict[str, str]) -> str:
    """Name the role this run inspects, so a report cannot be read as the other's.

    WI#1339: the suite runs separately in the bridge and the task container,
    which have separate homes. Every report line therefore says which role it
    describes; an unlabeled "5/6" was what let a bridge result be cleared by a
    task-container observation.
    """
    uid = transport.effective_uid()
    if uid == DEFAULT_BRIDGE_UID:
        return "bridge"
    if uid == DEFAULT_TASK_UID:
        return "task"
    if uid == 0:
        return "root"
    return f"uid-{uid}" if uid is not None else "unknown"


def parse_args(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="opencode2 worker runtime exposure smoke suite (WI#424 control 6)"
    )
    parser.add_argument(
        "--profile",
        choices=("build", "container", "remote"),
        default="build",
        help=(
            "build: inspect this image; container: run inside the worker "
            "container (podman exec); remote: drive a container from the host"
        ),
    )
    parser.add_argument(
        "--root",
        default="/",
        help="build profile only: image root to inspect (default /)",
    )
    parser.add_argument(
        "--container",
        default="",
        help="remote profile: worker container to inspect",
    )
    parser.add_argument(
        "--runtime",
        default=os.environ.get("CONTAINER_RT", "podman"),
        help="container profile: container runtime binary (default podman)",
    )
    parser.add_argument(
        "--config",
        default=DEFAULT_CONFIG,
        help=f"lane config to read share from (default {DEFAULT_CONFIG})",
    )
    parser.add_argument(
        "--wrapper",
        default=LANE_WRAPPER,
        help=f"installed opencode wrapper (default {LANE_WRAPPER})",
    )
    parser.add_argument(
        "--health-port",
        type=int,
        default=DEFAULT_HEALTH_PORT,
        help=f"in-container health port excepted from the listener rule (default {DEFAULT_HEALTH_PORT})",
    )
    parser.add_argument("--json", action="store_true", help="emit machine-readable output")
    parser.add_argument(
        "--role",
        default="",
        help=(
            "label the role this run inspects (bridge/task); defaults to the "
            "uid the transport reports"
        ),
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.profile == "remote":
        if not args.container:
            print(
                "runtime-smoke: --container is required for --profile remote",
                file=sys.stderr,
            )
            return 2
        runtime = shutil.which(args.runtime)
        if runtime is None:
            print(f"runtime-smoke: runtime not found: {args.runtime}", file=sys.stderr)
            return 2
        transport: Transport = ContainerTransport(runtime, args.container)
    else:
        transport = LocalTransport(args.root)

    try:
        env = build_env(transport, args.health_port)
    except OSError as exc:
        print(f"runtime-smoke: {exc}", file=sys.stderr)
        return 2
    role = args.role or role_label(transport, env)
    results = run_checks(transport, args.health_port, args.config, args.wrapper, env)
    failures = [result for result in results if not result.ok]
    inconclusive = [result for result in results if result.verdict == INCONCLUSIVE]
    if args.json:
        print(
            json.dumps(
                {
                    "profile": args.profile,
                    "role": role,
                    "results": [result.__dict__ for result in results],
                    "failed": len(failures),
                    "inconclusive": [result.name for result in inconclusive],
                },
                indent=2,
            )
        )
    else:
        for result in results:
            print(f"{status_label(result)}: {result.name}: {result.detail}")
        print(f"runtime-smoke[{role}]: {summary_line(results)}")
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
