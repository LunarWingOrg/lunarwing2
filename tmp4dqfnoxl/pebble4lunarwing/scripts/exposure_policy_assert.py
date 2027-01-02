#!/usr/bin/env python3
"""Static Pebble exposure policy checks (WI#357, WI#1131, WI#1143)."""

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

# WI#1143: the three regexes above read source only, but `bind_addr` gives
# HEALTH_BIND_HOST precedence over the loopback fallback — that is the whole
# point of the variable. So any surface that can deliver it into the image
# republishes the unauthenticated listener while the gate stays green. Every
# such surface in the lane is scanned and must carry a loopback value.
#
# WI#1145: the scan must not be limited to the `NAME=value` / `NAME: value`
# spellings, nor to a hardcoded launcher list. `ENV HEALTH_BIND_HOST 0.0.0.0`
# (the Dockerfile legacy space form) carries no `=` or `:` and slipped through
# entirely, and a launcher added under a new name was invisible because
# ENV_SURFACES was a fixed tuple. Both were measured green at master.
BIND_HOST_ENV = re.compile(
    r"HEALTH_BIND_HOST(?:\s*[=:]\s*|\s+)[\"']?([^\"'\s\\]+)"
)
ENV_SURFACES = ("Dockerfile", "docker-compose.yml", ".env.example")
# WI#1145: launchers are discovered, not listed — a new `entrypoint-*.sh` is a
# one-line delivery surface, and the sibling lanes (lunardepth, opencode2)
# already glob this for the same reason (pass-479/481).
LAUNCHER_GLOB = "entrypoint*.sh"
LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "localhost4", "localhost6", "::1"})

# WI#1143 leg N: the bypass does not even need the variable. A default
# synthesized one layer above `bind_addr_for` leaves BIND_CALL (main.rs
# untouched), LOOPBACK_FALLBACK (the helper's literal is simply never
# consulted) and ROUTABLE_BIND (no array literal) all satisfied, so the env
# pin alone cannot see it. `bind_addr` must read the environment and nothing
# else, and no routable host may be spelled as a string in the bind path.
#
# WI#1145: that leg only looked at a 600-char window *before* `bind_addr_for`
# and only at three `.or_else`/`.unwrap_or` spellings, so a default built as a
# *constructor* (`Ipv4Addr::UNSPECIFIED`, `Ipv6Addr::UNSPECIFIED`,
# `[0; 4].into()`, `IpAddr::from([0, 0, 0, 0])`) after the call, or an early
# `return` ahead of the opt-in check, passed. The whole body from the env read
# to the end of the resolver is now in scope.
ENV_READ = re.compile(r"std::env::var\(\s*\"HEALTH_BIND_HOST\"\s*\)")
DEFAULT_SYNTHESIS = (".or_else(", ".unwrap_or(", ".unwrap_or_default(")
# Constructor forms of an unspecified/routable host. A string literal is
# caught by ROUTABLE_HOST below; these are the shapes that carry no literal.
ROUTABLE_CONSTRUCTOR = re.compile(
    r"(?:Ipv4Addr::UNSPECIFIED"
    r"|Ipv6Addr::UNSPECIFIED"
    r"|\[\s*0\s*;\s*4\s*\]"
    r"|\[\s*0\s*;\s*16\s*\]"
    r"|\[\s*0u8\s*;\s*(?:4|16)\s*\]"
    r"|\(\s*0\s*,\s*0\s*,\s*0\s*,\s*0\s*\)"
    r"|to_socket_addrs"
    r"|SocketAddr::new\([^)]*(?:UNSPECIFIED|0\s*,\s*0\s*,\s*0\s*,\s*0))"
)
ROUTABLE_HOST = re.compile(r"\"\s*(?:0\.0\.0\.0|::|0:0:0:0:0:0:0:0)\s*\"")
# WI#1145: the refusal is the only backstop for the tenant-writable pebble.env,
# so nothing in the resolver may return ahead of it.
EARLY_RETURN = re.compile(r"\breturn\b")

# Comment stripping for the env scan: the gate must not forbid *documenting*
# the variable it deliberately allows. `# HEALTH_BIND_HOST=0.0.0.0` in
# .env.example is a comment, not a delivery surface (WI#1145 minor).
COMMENT_LINE = re.compile(r"^\s*#")
INLINE_COMMENT = re.compile(r"\s#.*$")


def strip_comments(text: str) -> str:
    """Drop whole-line and trailing comments so documentation is not a surface."""
    lines = []
    for line in text.splitlines():
        if COMMENT_LINE.match(line):
            continue
        lines.append(INLINE_COMMENT.sub("", line))
    return "\n".join(lines)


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


def env_surfaces(root: Path) -> list[Path]:
    """Every lane surface that can deliver HEALTH_BIND_HOST into the image.

    WI#1145: the fixed launcher names are replaced by a glob so a launcher
    added later is scanned without also having to be added here.
    """
    surfaces = [root / name for name in ENV_SURFACES]
    surfaces.extend(sorted(root.glob(LAUNCHER_GLOB)))
    return [path for path in surfaces if path.is_file()]


def check_health_bind_env(root: Path) -> None:
    """WI#1143: no lane surface may deliver a routable HEALTH_BIND_HOST.

    The source pin in :func:`check_health_bind` cannot see the image's
    environment, and ``bind_addr`` prefers the variable over the fallback, so
    an ``ENV``/``environment:``/``export`` carrying ``0.0.0.0`` republishes the
    unauthenticated listener with the gate green.

    WI#1145 widened this to the Dockerfile legacy space form
    (``ENV HEALTH_BIND_HOST 0.0.0.0``) and to every ``entrypoint*.sh`` the lane
    ships, and stopped counting commented lines as deliveries.
    """
    for path in env_surfaces(root):
        for value in BIND_HOST_ENV.findall(strip_comments(read(path))):
            if value not in LOOPBACK_HOSTS:
                raise ValueError(
                    f"{path.name}: HEALTH_BIND_HOST={value!r} republishes the "
                    "unauthenticated listener; the health listener is "
                    "unauthenticated and must default to loopback (WI#1131)"
                )


def enclosing_fn_body(text: str, index: int) -> str:
    """Brace-matched body of the function that contains ``index``.

    The resolver pins must be scoped to ``bind_addr`` itself: scanning to end
    of file would pick up ``return Ok(..)`` in the request handler and the
    test module, which are not part of the bind path.
    """
    start = text.rfind("fn ", 0, index)
    if start == -1:
        raise ValueError("src/health.rs: HEALTH_BIND_HOST read is not inside a function")
    try:
        open_brace = text.index("{", start)
    except ValueError as error:
        raise ValueError("src/health.rs: unparseable resolver signature") from error
    depth = 0
    for position in range(open_brace, len(text)):
        char = text[position]
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
            if depth == 0:
                return text[open_brace + 1:position]
    raise ValueError("src/health.rs: unterminated resolver body")


def check_health_bind_default(root: Path) -> None:
    """WI#1143 leg N: the pin belongs on the resolver's default.

    ``bind_addr_for``'s loopback fallback is only reached when the variable is
    absent, so it is not the default. ``bind_addr`` must read the environment
    and pass it straight through: a default synthesized between the read and
    the call publishes a routable listener with no variable set anywhere, and
    every source regex still matches.

    WI#1145: the scope is the whole ``bind_addr`` body from the env read
    onward — not a 600-char window *before* ``bind_addr_for`` — and it covers
    the constructor spellings of an unspecified host, which carry no string
    literal for ROUTABLE_HOST to see.
    """
    health_rs = read(root / "src/health.rs")
    match = ENV_READ.search(health_rs)
    if match is None:
        raise ValueError(
            "src/health.rs must resolve HEALTH_BIND_HOST through "
            "std::env::var(\"HEALTH_BIND_HOST\"); the health listener is "
            "unauthenticated and must default to loopback (WI#1131)"
        )
    body = enclosing_fn_body(health_rs, match.start())[match.end() - match.start():]
    if "bind_addr_for" not in body:
        raise ValueError(
            "src/health.rs must pass the HEALTH_BIND_HOST read straight into "
            "bind_addr_for; an unbounded resolver is how a routable default "
            "reappears (WI#1143)"
        )
    before_call = body[:body.index("bind_addr_for")]
    for construct in DEFAULT_SYNTHESIS:
        if construct in before_call:
            raise ValueError(
                f"src/health.rs synthesizes a default for HEALTH_BIND_HOST "
                f"({construct}); the unauthenticated listener must resolve to "
                "loopback when the variable is absent (WI#1143)"
            )
    # WI#1145: a routable address may be built anywhere in the resolver, not
    # only as a string before the call.
    constructor = ROUTABLE_CONSTRUCTOR.search(body)
    if constructor:
        raise ValueError(
            f"src/health.rs builds a routable health bind ({constructor.group(0)}); "
            "the health listener is unauthenticated and must resolve to loopback "
            "when the variable is absent (WI#1145)"
        )
    # WI#1145: the startup refusal is the only backstop for the tenant-writable
    # pebble.env, so it must not sit behind an early return.
    if EARLY_RETURN.search(body):
        raise ValueError(
            "src/health.rs returns before the routable-bind refusal can run; the "
            "startup refusal is the only backstop for the tenant-owned pebble.env "
            "and must be reached on every path (WI#1145)"
        )
    for name, text in (("src/main.rs", read(root / "src/main.rs")), ("src/health.rs", health_rs)):
        routable = ROUTABLE_HOST.search(text)
        if routable:
            raise ValueError(
                f"{name}: routable health bind host {routable.group(0)}; the health "
                "listener is unauthenticated and must default to loopback (WI#1131)"
            )


def source_policy(root: Path) -> None:
    missing = sorted(path for path in REQUIRED_FILES if not (root / path).is_file())
    if missing:
        raise ValueError(f"missing lane files: {', '.join(missing)}")
    check_health_bind(root)
    check_health_bind_env(root)
    check_health_bind_default(root)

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
