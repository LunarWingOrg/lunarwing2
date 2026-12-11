#!/usr/bin/env python3
"""Static Pebble exposure policy checks (WI#357, WI#1131)."""

import argparse
import re
from pathlib import Path

REQUIRED_FILES = {
    "AGENTS.md", "README.md", "Dockerfile", "docker-compose.yml", ".env.example",
    "entrypoint.sh", "entrypoint-split.sh",
    "src/main.rs", "src/health.rs", "src/bridge.rs",
    "scripts/exposure_policy_assert.py",
}

# WI#1131: the health listener is unauthenticated and serves /health (worker
# id, version, mode) plus /ready (task-runner readiness). Every peer on the
# tenant's worker egress network is L2-switched straight to it — same-bridge
# traffic never enters the per-tenant forward chain — so the bind must stay on
# container loopback. Pebble binds in Rust rather than through a shell
# launcher, so the pin is on the source instead of on a launch line.
BIND_CALL = re.compile(r"health::bind_addr\(\s*config\.health_port\s*\)")
ROUTABLE_BIND = re.compile(r"\[\s*0\s*,\s*0\s*,\s*0\s*,\s*0\s*\]")
LOOPBACK_FALLBACK = re.compile(r"IpAddr::from\(\s*\[\s*127\s*,\s*0\s*,\s*0\s*,\s*1\s*\]\s*\)")


def require(text: str, needles: list[str], label: str) -> None:
    for needle in needles:
        if needle not in text:
            raise ValueError(f"{label}: missing {needle}")


def forbid(text: str, needles: list[str], label: str) -> None:
    for needle in needles:
        if needle in text:
            raise ValueError(f"{label}: forbidden {needle}")


def read(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except OSError as error:
        raise ValueError(f"{path.name} unreadable: {error}") from error


def check_health_bind(root: Path) -> None:
    """WI#1131: the health listener must resolve to container loopback.

    ``main.rs`` must route the health address through ``health::bind_addr``
    (which defaults to 127.0.0.1 and only leaves loopback on an explicit
    ``HEALTH_BIND_HOST``) rather than binding a literal, and ``health.rs``
    must keep its loopback fallback. A hand-rolled ``[0, 0, 0, 0]`` in either
    file restores a listener every egress peer can read.
    """
    main_rs = read(root / "src/main.rs")
    if not BIND_CALL.search(main_rs):
        raise ValueError(
            "src/main.rs must resolve the health address through "
            "health::bind_addr(config.health_port); the health listener is "
            "unauthenticated and must default to loopback (WI#1131)"
        )
    for name, text in (("src/main.rs", main_rs), ("src/health.rs", read(root / "src/health.rs"))):
        match = ROUTABLE_BIND.search(text)
        if match:
            raise ValueError(
                f"{name}: routable health bind literal {match.group(0)}; the health "
                "listener is unauthenticated and must default to loopback (WI#1131)"
            )
    health_rs = read(root / "src/health.rs")
    if not LOOPBACK_FALLBACK.search(health_rs):
        raise ValueError(
            "src/health.rs must keep its loopback fallback address for the health "
            "bind (WI#1131)"
        )


def source_policy(root: Path) -> None:
    missing = sorted(path for path in REQUIRED_FILES if not (root / path).is_file())
    if missing:
        raise ValueError(f"missing lane files: {', '.join(missing)}")
    check_health_bind(root)

    bridge = read(root / "src/bridge.rs")
    require(bridge, ["lunarwing-agent-v1", "AGENT_AUTH_TOKEN_FILE"], "bridge")
    # The legacy alias must stay rejected; its only mentions are the doc note
    # and the negative negotiate_subprotocol tests, so pin the rejection itself.
    require(bridge, ['negotiate_subprotocol("ironclaw-agent-v1"), None'], "bridge")

    entrypoint = read(root / "entrypoint.sh")
    require(entrypoint, ["split-bridge", "split-task"], "entrypoint")
    split = read(root / "entrypoint-split.sh")
    require(split, ["AGENT_AUTH_TOKEN_FILE"], "split entrypoint")

    dockerfile = read(root / "Dockerfile")
    require(dockerfile, ["USER 10004:10004", "HEALTH_PORT=8443"], "Dockerfile")
    forbid(dockerfile, ["USER 0:0"], "Dockerfile")
    # The in-image probe must keep matching the loopback bind the pin enforces.
    require(dockerfile, ["http://127.0.0.1:8443/health"], "Dockerfile HEALTHCHECK")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--source", type=Path, required=True)
    args = parser.parse_args()
    source_policy(args.source.resolve())


if __name__ == "__main__":
    main()
