#!/usr/bin/env python3
"""WI#357 worker exposure policy — static assertions for the opencode2 lane.

Runs in two places with the same rules:

- the image Dockerfile (control 5: every image build fails when the policy
  regresses), additionally checking the built binary for OpenTunnel client
  markers via --binary;
- the repo CI guard .gitlab/scripts/check-worker-exposure-policy.sh
  (control 4), which also runs the v1-lane checks.

Assertions (opencode2 lane):
  1. config/opencode2.json parses and pins "share": "disabled" (control 3).
  2. config/opencode2.json pins "update": "disable".
  3. config/opencode2.json carries the shell deny rules for the
     self-exposure subcommands (control 2, config layer), and sets neither
     experimental.all_flags nor any pinned-off v2.7.0 registry flag. Every
     negative in the wrapper pin must name a reviewed registry key (WI#947):
     a removed flag fails instead of passing as a silent no-op.
  4. entrypoint.sh starts the server with a password and a loopback default
     hostname, never invokes service mode, never passes --service, defaults
     OPENCODE_BIN to the exposure-guard wrapper (not the real binary), and
     disables implicit service startup and re-derives the runtime config
     from /app/config at boot (controls 2+4; expected startup-shape checks).
  5. scripts/opencode-exposure-guard.sh exists and scans every argv token:
     service/pair subcommands, the --service flag, every --hostname
     occurrence, and `auth login` with an http(s) target (the well-known
     remote-config registration, WI#750) (control 2, wrapper layer). It also forces
     the reviewed eleven-negative OPENCODE_FLAGS pin right before it execs the real
     binary (WI#609, !2398 AAV-1; WI#785 AGN-2; WI#947): those two statements
     must be the last two code lines, and no other code line may launch the
     binary or touch the variable.
  6. --binary PATH: the built opencode binary contains no OpenTunnel client
     markers (controls 5 + 8).
  7. --image-filesystem: the installed boot files, scripts and config are
     root-owned and read-only (image builds only); every node_modules entry
     must be a root-owned regular file/directory without setuid/setgid or
     group/other write bits. For the v2 profile the
     installed wrapper is verified too: /usr/local/bin/opencode must be the
     byte-identical root-owned read-only executable exposure guard, PATH must
     resolve 'opencode' to it, the real binary is re-scanned for OpenTunnel
     markers (run-103 GD-2), LUNARWING_REAL_OPENCODE may not retarget the
     wrapper at build time, and the installed digest must match the
     LUNARWING_WRAPPER_SHA256 build-arg anchor (run-106 GJ-3). WI#425 GX-2
     adds the OPENCODE_BIN retarget refusal, the real binary's owner/mode,
     and the parent-directory checks; GX-3 requires all three execute bits.
     --image-root DIR (WI#425 out-of-band verification) checks a safely
     materialized tar export using --image-metadata from its tar headers and
     --image-env-file from the actual image config. Host ownership and the CI
     job's own environment are never treated as image facts; the CI driver
     separately pins the complete runtime config, including PATH order.
  8. WI#665/WI#745/WI#947: config/managed/opencode.json carries the exact
     reviewed policy set — the `integration.use` deny that withholds the
     OpenCode Console Library, and managed wildcard allows for every action
     upstream enforces — plus the sole ordinary setting `automations: false`.
     No other setting is allowed: a managed document outranks every other
     config layer, so any other key there would shadow the lane's own. The
     resource pattern covers both forms upstream builds (the bare integration
     ID for an environment credential and `<integration>#<account>` for a
     saved login); the installed /etc/opencode/opencode.json is root-owned,
     read-only, under non-writable parents, and byte-identical to the
     checkout's copy; and it is the only entry of /etc/opencode (upstream also
     loads a sibling `opencode.jsonc` from the managed directory, above
     `opencode.json`).
  9. WI#1120: health_server.py defaults --host to container loopback and every
     launcher that starts it passes --host 127.0.0.1 explicitly. The health
     listener is unauthenticated and, on the v2 lane, serves /config — the
     tenant's resolved provider baseURL set plus the expected endpoint — so a
     routable bind answers every peer on the tenant's worker egress network.
     The serve-bind checks above never covered this listener.

v1 lane (--lane opencode4lunarwing): only the share-disabled,
entrypoint-loopback and health-bind checks apply (v1 has no service mode or
tunnel; pairing is a v2 surface).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import stat
import sys

LANE_ROOT = pathlib.Path(__file__).resolve().parent.parent

# Strings that prove the OpenTunnel client was compiled into the binary.
# Checked case-sensitively against the raw bytes; the lane's own stub message
# ("OpenTunnel remote access is compiled out ...") deliberately avoids them.
OPENTUNNEL_MARKERS = (b"opentunnel.xyz", b"@opentunnel/client", b"@opentunnel/protocol")

# Deny rules the lane config must carry (control 2, config layer). Kept in
# sync with sessionPermissions() in scripts/opencode_task_executor.ts.
REQUIRED_SHELL_DENIES = tuple(f"*opencode {sub} *" for sub in ("service", "pair", "serve"))

# WI#947/WI#984/WI#1159/WI#1312: the complete v2.7.0 registry.
# compile_out_remote_tunnel.py parses the real registry and its test asserts
# that both copies stay identical.
REVIEWED_FLAGS = (
    "artifacts",
    "bifrost",
    "browser_stream_tunnel",
    "codemode_agents",
    "codemode_repl",
    "console_watches",
    "full_codemode",
    "home_memory",
    "machines",
    "mcp_apps",
    "media_blob",
    "model_promotions",
    "model_speeds",
    "portkey",
    "project_overlay",
    "rich_media",
    "session_asset",
    "side_threads",
    "sidebar_multi_select",
    "sqlite_fts",
    "todo",
    "tool_updates",
)
# Explicit negatives outrank every workspace config document. Keep the two
# existing Console surfaces off, close the four instruction/machine/
# persistence paths that experimental.all_flags could otherwise open, pin
# off the v2.4.4 browser-stream relay and Code Mode agent fan-out, keep the
# v2.5.1 surfaces that still have a flag, and close the two v2.7.0 provider
# sign-ins a workspace document or the `all` wildcard could otherwise open:
#   portkey      — offers Portkey in /connect and loads the models its key can
#                  use from its Model Catalog; an alternative provider path
#                  around the lane's own endpoint.
#   bifrost      — offers Bifrost in /connect and loads the models a Bifrost
#                  virtual key can use from the gateway; the same class of
#                  alternative provider path.
# The four v2.5.1 additions the review found reachable keep their flags and
# stay pinned:
#   mcp_apps      — renders an MCP server's interactive app in a frame that
#                   can call that server's tools; app-only tools are hidden
#                   from the model, so it changes what a server can do.
#   codemode_repl — keeps Code Mode declarations alive across execute calls,
#                   persisted to SQLite; persistent state across tasks.
# v2.7.0 removed the mcp_skills, identities, litellm and env_secrets flags, so
# they are deliberately absent here: a wrapper negative for a flag that no
# longer exists is a silent no-op. MCP skills, configured identities and
# LiteLLM sign-in are compiled out at their own decision points instead
# (scripts/compile_out_remote_tunnel.py, WI#1312); env_secrets was removed
# upstream and nothing reads its table. The remaining v2.5.1 additions keep
# their release-channel defaults and are not pinned: model_promotions
# (model-picker metadata), rich_media (TUI video display; no server surface in
# this lane) and full_codemode's codemode_repl dependency above.
# The v2.7.0 additions session_asset (a read-only session asset index),
# tool_updates (in-place tool updates on supporting models), side_threads and
# sidebar_multi_select (client-side /btw threads and sidebar selection) keep
# their release-channel defaults: none opens a new outbound channel or a
# remote instruction source.
# mcp_events, automations and opencode_api are deliberately absent: none is a
# registry key at v2.7.0; their controls are the compile-out, the managed
# setting, and the session permission rule.
PINNED_OFF_FLAGS = (
    "console_watches",
    "artifacts",
    "machines",
    "home_memory",
    "project_overlay",
    "browser_stream_tunnel",
    "codemode_agents",
    "portkey",
    "bifrost",
    "mcp_apps",
    "codemode_repl",
)
FORBIDDEN_EXPERIMENTAL_FLAGS = ("all_flags", *PINNED_OFF_FLAGS)
WRAPPER_FLAG_PIN = 'export OPENCODE_FLAGS="' + ",".join("-" + flag for flag in PINNED_OFF_FLAGS) + '"'
WRAPPER_EXEC = 'exec "$REAL_OPENCODE" "$@"'
REAL_BINARY_PATH = "/usr/local/lib/opencode2/opencode"
# SHA-256 over the wrapper's code lines (comments and blank lines stripped),
# so ANY code edit — including one the shape checks below do not name — needs
# a review of this checker in the same commit (WI#609 ABH-2).
WRAPPER_CODE_DIGEST = "ac27f85967acb1d99230751dcf8ad84302b5484abe090301c0f1997240d71350"
# Shell features that can make the wrapper's tail unreachable or change what
# its last two lines mean. The wrapper needs none of them. Dot-sourcing is
# refused wherever it appears, not only at a line start.
WRAPPER_FORBIDDEN_RE = re.compile(r"\b(alias|eval|source)\b|<<|(^|[;&|\s])\.\s")

# WI#665: the managed Console policy. opencode loads /etc/opencode as MANAGED
# settings above every project, global and explicit document, and evaluates a
# managed document's `policies` first, so this deny also holds when the real
# binary is started without the wrapper. `resource: "opencode*"` covers both
# forms upstream builds for `integration.use`: the bare integration ID for an
# environment credential (no stored account) and `<integration>#<account>` for
# a saved Console login. Upstream's bare-ID pattern would match the first only.
MANAGED_POLICY_INSTALLED = pathlib.Path("/etc/opencode/opencode.json")
MANAGED_POLICY_SOURCE = pathlib.Path("config/managed") / "opencode.json"
MANAGED_POLICY_INTEGRATION = "opencode"
MANAGED_POLICY_RESOURCE = "opencode*"
# WI#745: a denied integration's policies-only document ranks right after the
# managed ones, so a Console `deny` would otherwise remove the lane's provider,
# tools, MCP servers, skills, web search or plugins. Every action upstream
# enforces at the pin gets one managed wildcard allow, which outranks the
# Console document. All actions go through the same earliest-loaded policy
# precedence: a managed allow is the last match, so it wins. An allow never
# grants a permission the caller did not already have.
MANAGED_POLICY_ALLOW_ACTIONS = (
    "integration.use",
    "integration.connect",
    "provider.use",
    "tool.use",
    "mcp.use",
    "skill.use",
    "websearch.use",
    "plugin.use",
)
# A managed config document outranks every other layer for ordinary settings,
# so only the policies and the single WI#947 off switch are allowed. In
# particular an `experimental` or `model` key would shadow the lane's values.
# automations=false belongs here, not only in OPENCODE_CONFIG: managed settings
# are the sole layer that outranks a task-writable project document.
MANAGED_POLICY_ONLY_KEYS = frozenset({"policies", "automations"})
# The complete reviewed statement set. A managed allow outranks every lower
# layer's deny for its action, so it must be present deliberately, once, with
# the wildcard resource, and nothing else may be added.
MANAGED_POLICY_STATEMENTS = frozenset(
    {("integration.use", MANAGED_POLICY_RESOURCE, "deny")}
    | {(action, "*", "allow") for action in MANAGED_POLICY_ALLOW_ACTIONS}
)


def _managed_policy_covers(pattern: str) -> bool:
    """True when `pattern` denies both `integration.use` resource forms.

    Mirrors upstream's matcher (packages/core/src/util/wildcard.ts): `*` and
    `?` are the only metacharacters, everything else is literal, and the whole
    resource must match. Kept in the checker so the assertion tests what
    upstream will actually match, not the string we happen to ship.
    """
    def matches(resource: str) -> bool:
        escaped = re.sub(r"([.+^${}()|\[\]\\])", r"\\\1", pattern)
        escaped = escaped.replace("*", ".*").replace("?", ".")
        # Upstream's own special case: a pattern ending in " .*" also matches
        # without the trailing group.
        if escaped.endswith(" .*"):
            escaped = escaped[: -len(" .*")] + "( .*)?"
        return re.fullmatch(escaped, resource, re.DOTALL) is not None

    return matches(MANAGED_POLICY_INTEGRATION) and matches(f"{MANAGED_POLICY_INTEGRATION}#org_01")


def check_managed_policy(lane: pathlib.Path) -> None:
    """WI#665: the shipped managed policy denies the `opencode` integration."""
    source = lane / MANAGED_POLICY_SOURCE
    try:
        document = json.loads(source.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        fail(f"{source} does not parse: {error}")
        return
    if not isinstance(document, dict):
        fail(f"{source} must contain a JSON object (got {type(document).__name__})")
        return
    extra = sorted(set(document) - MANAGED_POLICY_ONLY_KEYS)
    if extra:
        fail(f"{source} must carry only {sorted(MANAGED_POLICY_ONLY_KEYS)} — a managed "
             f"document outranks every other config layer, so {extra} there would shadow "
             "the lane's own settings (WI#665)")
        return
    if document.get("automations") is not False:
        fail(f"{source} must pin \"automations\": false in the managed layer — "
             "a project or task config must not enable the scheduler (WI#947)")
        return
    statements = document.get("policies")
    if not isinstance(statements, list) or not statements:
        fail(f"{source} must carry a non-empty \"policies\" array (WI#665)")
        return
    malformed = [statement for statement in statements if not isinstance(statement, dict)]
    if malformed:
        fail(f"{source} must carry only policy objects, got {malformed} (WI#745)")
        return
    found = [
        (statement.get("action"), statement.get("resource"), statement.get("effect"))
        for statement in statements
    ]
    duplicates = sorted({item for item in found if found.count(item) > 1}, key=str)
    missing = sorted(MANAGED_POLICY_STATEMENTS - set(found), key=str)
    extra_statements = sorted(set(found) - MANAGED_POLICY_STATEMENTS, key=str)
    if duplicates or missing or extra_statements or len(found) != len(MANAGED_POLICY_STATEMENTS):
        fail(f"{source} must carry exactly the reviewed policy set (WI#745): "
             f"missing {missing}, unexpected {extra_statements}, duplicated {duplicates}")
        return
    # Statements within a document keep their order; the LAST match wins.
    # The wildcard allow must not lift the Console-specific deny.
    if found.index(("integration.use", "*", "allow")) > found.index(
        ("integration.use", MANAGED_POLICY_RESOURCE, "deny")
    ):
        fail(f"{source} integration.use wildcard allow must precede the Console deny (WI#745)")
        return
    denying = [resource for action, resource, effect in found
               if action == "integration.use" and effect == "deny"]
    if not all(_managed_policy_covers(resource) for resource in denying):
        fail(f"{source} integration.use deny must cover {MANAGED_POLICY_RESOURCE!r} "
             "for both the bare and the account-qualified resource (WI#665)")
        return
    check(f"{source} denies the {MANAGED_POLICY_INTEGRATION} integration, "
          "allows the eight upstream policy actions and pins automations=false "
          "in the managed layer")


def _managed_directory_extras(
    policy_path: pathlib.Path,
    image_root: pathlib.Path | None,
    records: dict[str, dict[str, int]] | None,
) -> list[str]:
    """Every entry of the managed directory other than the reviewed file.

    In-image this lists the directory. Out of band it reads the tar-header
    records, because the verifier materializes only the files it compares:
    names are relative to the directory and cover every depth.
    """
    directory = policy_path.parent
    if records is None:
        names = os.listdir(directory)
    else:
        if image_root is None:
            raise OSError("tar-header metadata requires an image root")
        try:
            relative = pathlib.Path(os.path.abspath(directory)).relative_to(
                pathlib.Path(os.path.abspath(image_root))
            )
        except ValueError as error:
            raise OSError(f"path {directory} escapes image root {image_root}") from error
        prefix = f"{relative.as_posix()}/"
        names = [name[len(prefix):] for name in records if name.startswith(prefix)]
    return sorted(name for name in names if name != policy_path.name)


def check_installed_managed_policy(
    lane: pathlib.Path,
    policy_path: pathlib.Path = MANAGED_POLICY_INSTALLED,
    *,
    owner_uid: int = 0,
    parent_root: pathlib.Path | None = None,
    image_root: pathlib.Path | None = None,
    image_metadata: dict[str, dict[str, int]] | None = None,
) -> None:
    """WI#665: the installed policy is root-owned, read-only, unchanged, alone.

    The build copies the checkout's file here, so an installed copy that no
    longer matches it, one the task user could rewrite, or a second managed
    document beside it would silently lift the deny. Checked in-image and
    from a tar export, like the wrapper.
    """
    try:
        metadata = _path_metadata(policy_path, image_root, image_metadata)
    except OSError as error:
        fail(f"managed policy {policy_path} is missing or unreadable: {error} (WI#665)")
        return
    if not stat.S_ISREG(metadata.st_mode):
        fail(f"managed policy {policy_path} must be a regular file, not a symlink "
             "or special file (WI#665)")
        return
    mode = stat.S_IMODE(metadata.st_mode)
    if metadata.st_uid != owner_uid:
        fail(f"managed policy {policy_path} must be owned by uid {owner_uid} "
             f"(got uid {metadata.st_uid}) (WI#665)")
        return
    if mode & 0o222:
        fail(f"managed policy {policy_path} must be read-only (mode {mode:o}) — "
             "the task user must not be able to lift the Console deny (WI#665)")
        return
    _check_parent_directories(
        "managed policy",
        policy_path,
        owner_uid=owner_uid,
        parent_root=parent_root,
        image_root=image_root,
        image_metadata=image_metadata,
    )
    # Upstream reads two names from the managed directory, `opencode.json` and
    # `opencode.jsonc` (packages/core/src/config/discovery.ts:12 and
    # config.ts:270-277 at the v2.3.2 pin), and the second one's policies
    # outrank the first's (config.ts:313-325), so a sibling document can lift
    # the reviewed deny while the reviewed file is untouched. The directory
    # is also a config directory entry (config.ts:275), the kind upstream
    # scans for skills and plugins. It must therefore hold the one reviewed
    # file and nothing else.
    try:
        extras = _managed_directory_extras(policy_path, image_root, image_metadata)
    except OSError as error:
        fail(f"managed directory {policy_path.parent} cannot be listed: {error} (WI#665)")
        return
    if extras:
        fail(f"managed directory {policy_path.parent} must hold only "
             f"{policy_path.name} (also found {extras}) — everything there is "
             "managed config, and a sibling opencode.jsonc outranks the reviewed "
             "deny (WI#665)")
    else:
        check(f"managed directory {policy_path.parent} holds only {policy_path.name}")
    try:
        installed = policy_path.read_text(encoding="utf-8")
    except OSError as error:
        fail(f"managed policy {policy_path} is missing or unreadable: {error} (WI#665)")
        return
    try:
        expected = (lane / MANAGED_POLICY_SOURCE).read_text(encoding="utf-8")
    except OSError as error:
        fail(f"managed policy source is unreadable: {error} (WI#665)")
        return
    if installed != expected:
        fail(f"managed policy {policy_path} differs from {MANAGED_POLICY_SOURCE} — "
             "the installed deny is not the reviewed one (WI#665)")
    else:
        check(f"installed managed policy {policy_path} is root-owned, read-only "
              "and matches the checkout")

failures: list[str] = []


def fail(message: str) -> None:
    failures.append(message)
    print(f"FAIL: {message}", file=sys.stderr)


def check(message: str) -> None:
    print(f"ok: {message}")


def check_flag_registry() -> None:
    """Reject a wrapper negative that v2.7.0 would silently ignore."""
    if len(set(REVIEWED_FLAGS)) != len(REVIEWED_FLAGS):
        fail("the reviewed v2.7.0 flag registry contains a duplicate key")
        return
    unknown = sorted(set(PINNED_OFF_FLAGS) - set(REVIEWED_FLAGS))
    if unknown:
        fail(f"wrapper pin contains a negative for non-existent flag(s) {unknown} — "
             "upstream ignores unknown OPENCODE_FLAGS entries; re-read the registry "
             "and replace the control before bumping (WI#947)")
        return
    check(f"wrapper pin names only reviewed v2.7.0 registry keys: {list(PINNED_OFF_FLAGS)}")


def check_config(lane: pathlib.Path, config_name: str, is_v2: bool) -> None:
    config_path = lane / "config" / config_name
    try:
        config = json.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        fail(f"{config_path} does not parse: {error}")
        return
    if config.get("share") == "disabled":
        check(f"{config_name} pins share=disabled")
    else:
        fail(f"{config_path} must pin \"share\": \"disabled\" (got {config.get('share')!r})")
    if not is_v2:
        return
    if config.get("update") == "disable":
        check("opencode2.json pins update=disable")
    else:
        fail(f"{config_path} must pin \"update\": \"disable\" (got {config.get('update')!r})")
    denies = {
        rule.get("resource")
        for rule in config.get("permissions", [])
        if isinstance(rule, dict)
        and rule.get("action") == "shell"
        and rule.get("effect") == "deny"
    }
    missing = [resource for resource in REQUIRED_SHELL_DENIES if resource not in denies]
    if missing:
        fail(f"{config_path} permissions must deny shell resources {missing}")
    else:
        check("opencode2.json carries the self-exposure shell deny rules")
    # Only an explicit false is accepted beside an absent key. Upstream drops
    # a malformed value, which means off, but a lane config that carries one
    # says something its author did not mean, so it fails here.
    experimental = config.get("experimental", {})
    if not isinstance(experimental, dict):
        fail(f"{config_path} \"experimental\" must be an object (got {type(experimental).__name__})")
        return
    opted_in = [
        key for key in FORBIDDEN_EXPERIMENTAL_FLAGS if experimental.get(key, False) is not False
    ]
    if opted_in:
        fail(f"{config_path} must not set experimental flags {opted_in} — every pinned-off "
             "flag stays off, whether it opens a remote instruction channel or publishes "
             "outbound (WI#609 AAV-1, WI#785 AGN-2)")
    else:
        check("opencode2.json leaves every pinned-off flag off")


def serve_invocation_lines(code: str) -> list[str]:
    r"""Lines of the '$OPENCODE_BIN" serve' invocation, joining continuations.

    The serve command spans several shell lines (trailing backslashes), so a
    plain '--hostname in code' check could be satisfied by an unrelated line
    (run-79 EI-8). Returns [] when no serve invocation exists.
    """
    lines = code.splitlines()
    for index, line in enumerate(lines):
        if re.search(r'"?\$OPENCODE_BIN"?\s+serve\b', line):
            block = [line.rstrip("\\").rstrip()]
            cursor = index + 1
            while cursor < len(lines) and lines[cursor - 1].rstrip().endswith("\\"):
                block.append(lines[cursor].rstrip("\\").rstrip())
                cursor += 1
            return block
    return []


def check_entrypoint(lane: pathlib.Path, is_v2: bool) -> None:
    entrypoint = lane / "entrypoint.sh"
    try:
        text = entrypoint.read_text(encoding="utf-8")
    except OSError as error:
        fail(f"{entrypoint} unreadable: {error}")
        return
    # Service mode / pairing must never appear as an invocation. Strip comment
    # lines first: prose (like this policy's rationale) may name them.
    code = "\n".join(
        line for line in text.splitlines() if not line.lstrip().startswith("#")
    )
    for subcommand in ("service", "pair"):
        if re.search(rf'(?:opencode|OPENCODE_BIN)"?\s+{subcommand}\b', code):
            fail(f"{entrypoint} invokes 'opencode {subcommand}' — service mode is forbidden")
            break
    else:
        check("entrypoint.sh never invokes service mode or pairing")
    if "--service" in code:
        # run-79 EI-3: serve --service is service mode via a flag.
        fail(f"{entrypoint} passes --service — service mode is forbidden")
    else:
        check("entrypoint.sh never passes --service")
    if 'OPENCODE_SERVE_HOST="${OPENCODE_SERVE_HOST:-127.0.0.1}"' in text:
        check("entrypoint.sh defaults the server bind to loopback")
    else:
        fail(f"{entrypoint} lost its loopback OPENCODE_SERVE_HOST default")
    serve_lines = serve_invocation_lines(code)
    if serve_lines and any("--hostname" in line for line in serve_lines):
        check("entrypoint.sh starts the server with an explicit --hostname")
    else:
        fail(f"{entrypoint} must start the server via serve with --hostname")
    if is_v2:
        # run-79 EI-3: OPENCODE_BIN must resolve to the wrapper, not the real
        # binary at /usr/local/lib/opencode2/opencode.
        if 'OPENCODE_BIN="${OPENCODE_BIN:-/usr/local/bin/opencode}"' in text:
            check("entrypoint.sh runs opencode through the exposure-guard wrapper")
        else:
            fail(f"{entrypoint} must default OPENCODE_BIN to the wrapper at "
                 "/usr/local/bin/opencode (not the real binary)")
        # v2's serve authenticates; the password invariant is v2-only because
        # the v1 bridge sends no credential (v1's cli/cmd/serve.ts does honour
        # OPENCODE_SERVER_PASSWORD at v1.19.5, so a future v1 hardening could
        # adopt the same per-boot shared password this lane exports). Structural:
        # the export must be executable code, not prose naming the variable
        # (run-79 EI-8 — a comment could satisfy a substring check).
        if re.search(r'^\s*export OPENCODE_PASSWORD\b', code, re.MULTILINE):
            check("entrypoint.sh sets a server password")
        else:
            fail(f"{entrypoint} must export OPENCODE_PASSWORD before serve")
        # FB-1: implicit Service.ensure spawns the real binary, so argv checks
        # alone cannot stop it. Pin the boot-time default before mode dispatch.
        # FB-7: the reset must honour OPENCODE_CONFIG_DIR like upstream;
        # FB-6: it must remove an agent-planted FIFO/dir/symlink before the
        # write (a bare redirect hangs, crashes, or follows the symlink).
        boot = code.split('case "$MODE" in', 1)[0]
        service_setup = (
            'SERVICE_CONFIG_DIR="${OPENCODE_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/opencode}"',
            'mkdir -p "$SERVICE_CONFIG_DIR"',
            "printf '%s\\n' '{\"disabled\": true}' > \"$SERVICE_CONFIG_DIR/service.json\"",
        )
        if all(line in boot.splitlines() for line in service_setup):
            check("entrypoint.sh disables implicit shared-service startup at boot")
        else:
            fail(f"{entrypoint} must write service.json with disabled=true before mode dispatch")
        # FB-6: without the removal a planted FIFO/dir/symlink at the reset
        # path hangs the boot, crashes it, or redirects the write.
        if 'rm -rf -- "$SERVICE_CONFIG_DIR/service.json"' in boot.splitlines():
            check("entrypoint.sh removes a planted service.json before the reset")
        else:
            fail(f"{entrypoint} must remove a planted service.json before the reset")
        # run-79 EI-5: the workspace config copy is untrusted — it must be
        # regenerated from the root-owned /app/config at every boot (copy or
        # symlink). The live copy remains agent-writable within a session.
        copies = 'cp /app/config/opencode2.json "$config_file"' in code
        links = 'ln -sfn /app/config/opencode2.json "$config_file"' in code
        if copies or links:
            check("entrypoint.sh re-derives the runtime config from /app/config at boot")
        else:
            fail(f"{entrypoint} must materialize the runtime config from "
                 "/app/config/opencode2.json (copy or symlink) at every boot")
        # WI#1039: the target and parent live in the agent's own workspace
        # mount, so the agent can plant a regular file, directory or FIFO at
        # either before boot. A plain rm -f dies on a directory and mkdir -p
        # dies on a regular .opencode; with set -e either crash-loops the lane.
        boot_lines = [line.strip() for line in boot.splitlines()]
        config_plant_guards = (
            'rm -rf -- "$WORKSPACE_ROOT/.opencode"',
            'rm -rf -- "$config_file"',
        )
        if all(line in boot_lines for line in config_plant_guards):
            check("entrypoint.sh removes agent plants at the config path before writing")
        else:
            fail(f"{entrypoint} must rm -rf a planted .opencode and runtime config "
                 "before materializing (a directory or FIFO plant crash-loops the boot)")
        # WI#1039: the baseURL lever is only detectable when the rendered value
        # is on disk to compare against. The health server re-reads it per
        # request at /config; without the record there is nothing to compare.
        if 'OPENCODE2_EXPECTED_BASE_URL_FILE:-$WORKSPACE_ROOT/.opencode/expected-base-url' in boot:
            check("entrypoint.sh records the rendered baseURL for the runtime check")
        else:
            fail(f"{entrypoint} must record OPENCODE2_BASE_URL to "
                 "$WORKSPACE_ROOT/.opencode/expected-base-url (WI#1039)")
        # WI#1047: the record sits in the same agent-writable mount, so the
        # write needs the plant guard too — a planted directory dies under
        # set -e and a FIFO blocks the redirect in open() with no timeout.
        if 'rm -rf -- "$expected_base_url_file"' in boot_lines:
            check("entrypoint.sh removes agent plants at the baseURL record before writing")
        else:
            fail(f"{entrypoint} must rm -rf the expected-base-url record before writing "
                 "(a directory plant crash-loops the boot, a FIFO wedges it, WI#1047)")
        # WI#665: the hosted Console Library is an instruction channel whenever
        # its credential and egress are both present. Keep the credential gate
        # ahead of role dispatch so neither the bridge nor task role skips it.
        early, role_boundary, _ = code.partition(
            'if [[ "${LUNARWING_ROOTFUL_WORKSPACE:-}" == 1 ]]; then'
        )
        console_guard = (
            'case "${LUNARWING_ALLOW_OPENCODE_CONSOLE_CREDENTIAL:-0}" in',
            'if [ -n "${OPENCODE_API_KEY+x}" ]; then',
            'die "OPENCODE_API_KEY is present; refusing startup without '
            'LUNARWING_ALLOW_OPENCODE_CONSOLE_CREDENTIAL=1',
        )
        if role_boundary and all(fragment in early for fragment in console_guard):
            check("entrypoint.sh gates OpenCode Console credentials before role dispatch")
        else:
            fail(f"{entrypoint} must refuse an unacknowledged OPENCODE_API_KEY "
                 "before role dispatch (WI#665)")


def check_health_bind(lane: pathlib.Path) -> None:
    """WI#1120: the health listener must stay on container loopback.

    The serve-bind checks in :func:`check_entrypoint` cover the opencode
    server only. ``health_server.py`` is a second, unauthenticated listener in
    the same image — and on the v2 lane it serves ``/config``, which answers
    with the tenant's resolved provider ``baseURL`` set plus the expected
    endpoint. A routable bind there answers every peer on the tenant's worker
    egress network, so both the parser default and every launch site are
    pinned here: an explicit ``--host`` wins over the default, so either one
    alone would be enough and neither one is trusted alone.
    """
    server = lane / "health_server.py"
    try:
        server_text = server.read_text(encoding="utf-8")
    except OSError as error:
        fail(f"{server} unreadable: {error}")
        return
    default = re.search(
        r'add_argument\(\s*"--host"\s*,\s*default="([^"]*)"', server_text
    )
    if default is None:
        fail(f"{server} must keep its explicit --host default (WI#1120)")
    elif default.group(1) != "127.0.0.1":
        fail(f"{server} defaults --host to {default.group(1)!r}; the health "
             "listener is unauthenticated and must default to loopback (WI#1120)")
    else:
        check("health_server.py defaults its bind to loopback")

    launchers = [lane / "entrypoint.sh", lane / "entrypoint-split.sh"]
    missing = []
    for launcher in launchers:
        try:
            text = launcher.read_text(encoding="utf-8")
        except OSError:
            continue
        code = "\n".join(
            line for line in text.splitlines() if not line.lstrip().startswith("#")
        )
        launches = [
            line for line in code.splitlines()
            if "health_server.py" in line
            and not line.lstrip().startswith(("log ", "echo ", "printf "))
        ]
        if not launches:
            # A commented-out launch satisfies neither half of the pin, and the
            # health server is what the orchestration probes depend on.
            missing.append(f"{launcher.name}: starts no health_server.py at all")
            continue
        for line in launches:
            if not re.search(r"--host[= ]+127\.0\.0\.1\b", line):
                missing.append(f"{launcher.name}: {line.strip()}")
    if missing:
        fail("every health_server.py launch must pass --host 127.0.0.1 (WI#1120): "
             + "; ".join(missing))
    else:
        check("every health_server.py launcher passes --host 127.0.0.1")


def check_split_launcher(lane: pathlib.Path) -> None:
    """WI#1047: the bridge role repeats the baseURL record write.

    ``2>/dev/null || true`` cannot save a planted FIFO — the block is in
    ``open()``, before any error can be discarded — so the path must be
    removed first, exactly as in the task entrypoint.
    """
    launcher = lane / "entrypoint-split.sh"
    try:
        text = launcher.read_text(encoding="utf-8")
    except OSError as error:
        fail(f"{launcher} unreadable: {error}")
        return
    code = "\n".join(
        line for line in text.splitlines() if not line.lstrip().startswith("#")
    )
    if 'OPENCODE2_EXPECTED_BASE_URL_FILE:-$WORKSPACE_ROOT/.opencode/expected-base-url' not in code:
        fail(f"{launcher} must keep the split bridge's baseURL record write (WI#1039)")
    elif 'rm -rf -- "$expected_base_url_file"' not in code:
        fail(f"{launcher} must rm -rf the expected-base-url record before writing "
             "(a FIFO plant blocks the redirect in open(), WI#1047)")
    else:
        check("entrypoint-split.sh removes agent plants at the baseURL record before writing")


def check_wrapper(lane: pathlib.Path) -> None:
    wrapper = lane / "scripts" / "opencode-exposure-guard.sh"
    try:
        text = wrapper.read_text(encoding="utf-8")
    except OSError:
        fail(f"{wrapper} is missing — the binary wrapper is the control-2 layer that "
             "permission rules cannot cover (bash -c, absolute paths)")
        return
    # run-79 EI-2/EI-3, run-84 EU-2: the wrapper must scan EVERY argv token —
    # a \$1-only dispatch misses global flags before the subcommand and
    # repeated --hostname values.
    required_fragments = (
        ('for arg in "$@"', "scan every argv token"),
        ("service) refuse", "refuse the 'service' subcommand"),
        ("pair) refuse", "refuse the 'pair' subcommand"),
        ("upgrade | update) refuse", "refuse the self-upgrade subcommand and its alias"),
        ("--service | --service=*) refuse", "refuse the --service flag"),
        ('--hostname=*) is_loopback', "check every --hostname=value occurrence"),
        ('[ "$want_host" = 0 ]', "refuse a dangling --hostname"),
        ("auth) want_login=1", "track the 'auth' subcommand"),
        ('elif [ "$want_login" = 1 ]', "look for 'login' across interleaved flags"),
        ("login) want_login=0; in_login=1", "track 'auth login'"),
        ('[ "$in_login" = 1 ]', "check every token after 'auth login'"),
        ('is_http_url "$arg" && refuse', "refuse an http(s) auth login target"),
        ("http:* | https:*) return 0 ;;", "recognise an http(s) URL scheme, case-insensitively"),
        ('while [ "${#lead}" -lt 6 ]; do', "read the first six significant characters of the target"),
        ("[[:cntrl:]\\ ]*) ;;", "skip control characters and spaces in the target"),
        ("[Hh]*) lead=${lead}h ;;", "fold the scheme letters to lower case"),
    )
    missing = [what for fragment, what in required_fragments if fragment not in text]
    if missing:
        fail(f"{wrapper} lost required guard shape: {missing} — the wrapper must "
             "scan every argv token, not only $1")
    else:
        check("wrapper scans every argv token (service/pair/--service/--hostname/auth login url)")
    # WI#609 AAV-1 / ABE-3 / ABH-2: the pin only holds if every start of the
    # real binary passes through it. This is a shape check on a reviewed
    # file, strict about the text instead of clever about the shell: the
    # last two code lines are the pin and the exec, unindented (not inside a
    # block or a function); nothing else in the code launches the binary,
    # names the variable, or uses a feature that could skip or redefine the
    # tail; and no line before the pin ends in a shell operator that
    # continues into it. On top of the named rules the whole code body must
    # match its reviewed digest, so any code edit fails until this checker is
    # reviewed in the same commit. The behaviour tests and the review cover
    # the committed file.
    raw_code = [line for line in text.splitlines() if line.strip() and not line.strip().startswith("#")]
    code = [line.strip() for line in raw_code]

    def lines_with(needle: str) -> int:
        return sum(1 for line in code if needle in line)

    problems = []
    if raw_code[-2:] != [WRAPPER_FLAG_PIN, WRAPPER_EXEC]:
        problems.append("the last two code lines are not the unindented pin and exec")
    if sum(1 for line in code if re.search(r"\bexec\b", line)) != 1:
        problems.append("the number of code lines using exec is not exactly one")
    if lines_with("REAL_OPENCODE") != 2:
        problems.append("REAL_OPENCODE is used outside its assignment and the final exec")
    if lines_with(REAL_BINARY_PATH) != 1:
        problems.append("the real binary path appears outside the REAL_OPENCODE default")
    if lines_with("OPENCODE_FLAGS") != 1:
        problems.append("another code line names OPENCODE_FLAGS")
    if any(WRAPPER_FORBIDDEN_RE.search(line) for line in code):
        problems.append("alias, eval, source, dot-sourcing or a here-document is used")
    if len(code) >= 3 and code[-3].endswith("\\"):
        problems.append("the line before the pin ends in a continuation")
    if len(code) >= 3 and code[-3].endswith(("&&", "||", "|", "()")):
        problems.append("the line before the pin ends in a shell operator that continues into it")
    if problems:
        fail(f"{wrapper} must end with exactly {WRAPPER_FLAG_PIN!r} then {WRAPPER_EXEC!r} and "
             f"launch the real binary nowhere else: {problems} — every pinned flag "
             "stay off (WI#609 AAV-1, WI#785 AGN-2, WI#947)")
        return
    digest = hashlib.sha256("\n".join(code).encode()).hexdigest()
    if digest != WRAPPER_CODE_DIGEST:
        fail(f"{wrapper} code lines differ from the reviewed digest ({digest[:12]}…) — any "
             "wrapper code edit must be reviewed and WRAPPER_CODE_DIGEST updated in the same "
             "commit (WI#609 ABH-2)")
        return
    check(f"wrapper forces {WRAPPER_FLAG_PIN.removeprefix('export ')} before the real binary starts")


def check_binary(binary: pathlib.Path) -> None:
    try:
        data = binary.read_bytes()
    except OSError as error:
        fail(f"{binary} unreadable: {error}")
        return
    for marker in OPENTUNNEL_MARKERS:
        if marker in data:
            fail(f"{binary} contains OpenTunnel client marker {marker.decode()!r} — "
                 "compile the tunnel out (scripts/compile_out_remote_tunnel.py)")
            return
    check(f"{binary.name} contains no OpenTunnel client markers")


def _path_metadata(
    path: pathlib.Path,
    image_root: pathlib.Path | None,
    records: dict[str, dict[str, int]] | None,
) -> os.stat_result:
    if records is None:
        return path.lstat()
    if image_root is None:
        raise OSError("tar-header metadata requires an image root")
    try:
        relative = pathlib.Path(os.path.abspath(path)).relative_to(
            pathlib.Path(os.path.abspath(image_root))
        )
    except ValueError as error:
        raise OSError(f"path {path} escapes image root {image_root}") from error
    key = "" if relative == pathlib.Path(".") else relative.as_posix()
    record = records.get(key)
    if record is None:
        raise OSError(f"no tar-header metadata for {key or '/'}")
    return os.stat_result((
        record["mode"], 0, 0, 0, record["uid"], record["gid"], 0, 0, 0, 0,
    ))


def _dependency_paths(
    tree: pathlib.Path,
    image_root: pathlib.Path | None,
    records: dict[str, dict[str, int]] | None,
) -> list[pathlib.Path]:
    if records is None:
        return [tree, *tree.rglob("*")]
    if image_root is None:
        raise OSError("tar-header metadata requires an image root")
    try:
        relative = pathlib.Path(os.path.abspath(tree)).relative_to(
            pathlib.Path(os.path.abspath(image_root))
        )
    except ValueError as error:
        raise OSError(f"path {tree} escapes image root {image_root}") from error
    prefix = relative.as_posix()
    descendants = sorted(name for name in records if name.startswith(f"{prefix}/"))
    return [
        tree,
        *(image_root.joinpath(*pathlib.PurePosixPath(name).parts) for name in descendants),
    ]


def _check_dependency_tree(
    lane: pathlib.Path,
    image_root: pathlib.Path | None,
    image_metadata: dict[str, dict[str, int]] | None,
) -> None:
    tree = lane / "node_modules"
    try:
        paths = _dependency_paths(tree, image_root, image_metadata)
    except OSError as error:
        fail(f"dependency tree {tree} is unreadable: {error}")
        return
    for path in paths:
        try:
            metadata = _path_metadata(path, image_root, image_metadata)
        except OSError as error:
            fail(f"dependency path {path} is missing or unreadable: {error}")
            continue
        if not (stat.S_ISREG(metadata.st_mode) or stat.S_ISDIR(metadata.st_mode)):
            fail(f"dependency path {path} must be a regular file or directory, "
                 "not a symlink or special file")
            continue
        if metadata.st_uid != 0 or metadata.st_gid != 0:
            fail(f"dependency path {path} must be owned by root:root")
            continue
        mode = stat.S_IMODE(metadata.st_mode)
        if mode & 0o6022:
            fail(f"dependency path {path} has privilege or write bits {mode:o}")
    if not failures:
        check("image dependencies carry no privilege or group/other write bits")


def check_image_filesystem(
    lane: pathlib.Path,
    *,
    image_root: pathlib.Path | None = None,
    image_metadata: dict[str, dict[str, int]] | None = None,
) -> None:
    """FB-4: check image ownership/modes, from tar headers out of band."""
    paths = [lane, *(lane / name for name in (
        "entrypoint.sh", "entrypoint-split.sh", "health_server.py", "agent_comm_protocol.json",
    ))]
    for name in ("scripts", "config"):
        tree = lane / name
        paths.extend((tree, *tree.rglob("*")))
    for path in paths:
        try:
            metadata = _path_metadata(path, image_root, image_metadata)
        except OSError as error:
            fail(f"image policy file unreadable: {path}: {error}")
            continue
        writable = metadata.st_mode & (0o022 if path == lane else 0o222)
        if metadata.st_uid != 0 or writable or stat.S_ISLNK(metadata.st_mode):
            fail(f"image policy path must be root-owned and read-only: {path}")
    if not failures:
        check("image boot files, scripts and config are root-owned and read-only")
    _check_dependency_tree(lane, image_root, image_metadata)


def _check_real_binary_metadata(
    label: str,
    path: pathlib.Path,
    *,
    owner_uid: int,
    image_root: pathlib.Path | None = None,
    image_metadata: dict[str, dict[str, int]] | None = None,
) -> bool:
    try:
        metadata = _path_metadata(path, image_root, image_metadata)
    except OSError as error:
        fail(f"{label} {path} is missing or unreadable: {error}")
        return False
    if not stat.S_ISREG(metadata.st_mode):
        fail(f"{label} {path} must be a regular file, not a symlink or special file")
        return False
    mode = stat.S_IMODE(metadata.st_mode)
    if metadata.st_uid != owner_uid:
        fail(f"{label} {path} must be owned by uid {owner_uid} (got uid {metadata.st_uid})")
        return False
    if mode & 0o6022:
        fail(f"{label} {path} must not carry setuid/setgid and must not be "
             f"group- or other-writable (mode {mode:o})")
        return False
    return True


def _check_parent_directories(
    label: str,
    path: pathlib.Path,
    *,
    owner_uid: int,
    parent_root: pathlib.Path | None = None,
    image_root: pathlib.Path | None = None,
    image_metadata: dict[str, dict[str, int]] | None = None,
) -> bool:
    """Check parents through, but never above, the trusted filesystem root."""
    absolute_path = pathlib.Path(os.path.abspath(path))
    root = pathlib.Path(os.path.abspath(parent_root or absolute_path.anchor))
    if root not in absolute_path.parents:
        fail(f"{label} path {absolute_path} is outside the trusted parent root {root}")
        return False

    ok = True
    for parent in absolute_path.parents:
        try:
            metadata = _path_metadata(parent, image_root, image_metadata)
        except OSError as error:
            fail(f"{label} parent {parent} is missing or unreadable: {error}")
            ok = False
            if parent == root:
                break
            continue
        if not stat.S_ISDIR(metadata.st_mode):
            fail(f"{label} parent {parent} must be a directory")
            ok = False
        mode = stat.S_IMODE(metadata.st_mode)
        if metadata.st_uid not in (owner_uid, 0):
            fail(f"{label} parent {parent} must be owned by uid {owner_uid} or root "
                 f"(got uid {metadata.st_uid})")
            ok = False
        if mode & 0o022 and not (
            mode & stat.S_ISVTX and metadata.st_uid in (owner_uid, 0)
        ):
            fail(f"{label} parent {parent} must not be group- or other-writable "
                 f"(mode {mode:o}) — a writable parent allows entry replacement")
            ok = False
        if parent == root:
            break
    return ok


def _read_installed_wrapper(
    lane: pathlib.Path,
    wrapper_path: pathlib.Path,
    environment: dict[str, str],
    *,
    owner_uid: int,
    wrapper_sha256: str | None,
    image_root: pathlib.Path | None,
    image_metadata: dict[str, dict[str, int]] | None,
) -> bytes | None:
    try:
        metadata = _path_metadata(wrapper_path, image_root, image_metadata)
    except OSError as error:
        fail(f"installed wrapper {wrapper_path} is missing or unreadable: {error}")
        return None
    if not stat.S_ISREG(metadata.st_mode):
        fail(f"installed wrapper {wrapper_path} must be a regular file, not a symlink")
        return None
    if metadata.st_uid != owner_uid:
        fail(f"installed wrapper {wrapper_path} must be owned by uid {owner_uid}")
        return None
    if stat.S_IMODE(metadata.st_mode) & 0o6022:
        fail(f"installed wrapper {wrapper_path} must not carry setuid/setgid and "
             "must not be group- or other-writable")
        return None
    if (stat.S_IMODE(metadata.st_mode) & 0o111) != 0o111:
        fail(f"installed wrapper {wrapper_path} must be executable by user, group "
             f"and other (mode {stat.S_IMODE(metadata.st_mode):o}) — a root-owned "
             f"0744 wrapper bricks the runtime user (WI#425 GX-3)")
        return None

    source = lane / "scripts" / "opencode-exposure-guard.sh"
    try:
        installed = wrapper_path.read_bytes()
        expected = source.read_bytes()
    except OSError as error:
        fail(f"installed wrapper comparison unreadable: {error}")
        return None
    if installed != expected:
        fail(f"installed wrapper {wrapper_path} is not byte-identical to {source} — "
             "replaced after the scan (run-103 GD-2)")
        return None
    anchor = wrapper_sha256 if wrapper_sha256 is not None else environment.get(
        "LUNARWING_WRAPPER_SHA256", ""
    )
    installed_digest = hashlib.sha256(installed).hexdigest()
    if not anchor:
        fail("LUNARWING_WRAPPER_SHA256 (the checkout's wrapper digest) is missing — "
             "the installed wrapper cannot be anchored (run-106 GJ-3a)")
        return None
    if anchor != installed_digest:
        fail(f"installed wrapper {wrapper_path} digest {installed_digest} does not "
             "match the LUNARWING_WRAPPER_SHA256 build-arg anchor — rewritten "
             "together with the in-image reference (run-106 GJ-3a)")
        return None
    return installed


def _override_path(value: str, image_root: pathlib.Path | None) -> pathlib.Path | None:
    path = pathlib.Path(value)
    if image_root is None:
        return path
    if not path.is_absolute() or ".." in path.parts:
        return None
    return image_root.joinpath(*path.parts[1:])


def _check_wrapper_environment(
    environment: dict[str, str],
    wrapper_path: pathlib.Path,
    binary_path: pathlib.Path,
    image_root: pathlib.Path | None,
) -> None:
    if environment.get("OPENCODE_DISABLE_AUTOUPDATE") != "1":
        fail("OPENCODE_DISABLE_AUTOUPDATE=1 must be set in the image environment — "
             "the updater ignores the lane config's update pin")
    expected_wrapper = pathlib.Path("/usr/local/bin/opencode") if image_root else wrapper_path
    expected_binary = (
        pathlib.Path("/usr/local/lib/opencode2/opencode") if image_root else binary_path
    )
    overrides = (
        ("LUNARWING_REAL_OPENCODE", expected_binary, "run-106 GJ-3b"),
        ("OPENCODE_BIN", expected_wrapper, "WI#425 GX-2"),
    )
    for key, expected, reason in overrides:
        value = environment.get(key, "")
        if not value or pathlib.Path(value) == expected:
            continue
        fail(f"{key}={value!r} is set in the image environment — it must resolve to "
             f"{expected} ({reason})")
        mapped = _override_path(value, image_root)
        if mapped is not None:
            check_binary(mapped)


def check_installed_wrapper(
    lane: pathlib.Path,
    wrapper_path: pathlib.Path = pathlib.Path("/usr/local/bin/opencode"),
    binary_path: pathlib.Path = pathlib.Path("/usr/local/lib/opencode2/opencode"),
    *,
    owner_uid: int = 0,
    wrapper_sha256: str | None = None,
    check_path_resolution: bool = True,
    parent_root: pathlib.Path | None = None,
    environ: dict[str, str] | None = None,
    image_root: pathlib.Path | None = None,
    image_metadata: dict[str, dict[str, int]] | None = None,
) -> None:
    """Verify the installed wrapper and binary, in-image or from a tar export."""
    environment = os.environ if environ is None else environ
    installed = _read_installed_wrapper(
        lane,
        wrapper_path,
        environment,
        owner_uid=owner_uid,
        wrapper_sha256=wrapper_sha256,
        image_root=image_root,
        image_metadata=image_metadata,
    )
    if installed is None:
        return
    _check_wrapper_environment(environment, wrapper_path, binary_path, image_root)
    if check_path_resolution:
        resolved = shutil.which("opencode", path=environment.get("PATH"))
        if resolved is None or pathlib.Path(resolved) != wrapper_path:
            fail(f"'opencode' on PATH must resolve to the wrapper {wrapper_path} "
                 f"(got {resolved!r}) — an earlier PATH dir shadows the guard")
            return
    binary_ok = _check_real_binary_metadata(
        "real binary",
        binary_path,
        owner_uid=owner_uid,
        image_root=image_root,
        image_metadata=image_metadata,
    )
    for label, path in (("wrapper", wrapper_path), ("real binary", binary_path)):
        _check_parent_directories(
            label,
            path,
            owner_uid=owner_uid,
            parent_root=parent_root,
            image_root=image_root,
            image_metadata=image_metadata,
        )
    if binary_ok:
        check_binary(binary_path)
    if not failures:
        check(f"installed wrapper {wrapper_path} is the exposure guard "
              "and the real binary carries no tunnel markers")


def _json_object(path: pathlib.Path, label: str) -> dict:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise ValueError(f"cannot read {label} {path}: {error}") from error
    if not isinstance(value, dict):
        raise ValueError(f"{label} {path} must contain a JSON object")
    return value


def _out_of_band_inputs(args: argparse.Namespace) -> tuple[dict | None, dict | None]:
    if args.image_root is None:
        if args.image_metadata is not None or args.image_env_file is not None:
            raise ValueError("--image-metadata and --image-env-file require --image-root")
        return None, None
    if not args.image_filesystem:
        raise ValueError("--image-root requires --image-filesystem")
    if args.image_metadata is None or args.image_env_file is None:
        raise ValueError("--image-root requires --image-metadata and --image-env-file")

    metadata = _json_object(args.image_metadata, "image metadata")
    for key, record in metadata.items():
        path = pathlib.PurePosixPath(key)
        canonical = "" if key == "" else path.as_posix()
        if key != canonical or path.is_absolute() or ".." in path.parts:
            raise ValueError(f"image metadata has a non-canonical path {key!r}")
        if not isinstance(record, dict) or any(
            type(record.get(field)) is not int or record[field] < 0
            for field in ("mode", "uid", "gid")
        ):
            raise ValueError(f"image metadata for {key!r} needs integer mode/uid/gid")
    environment = _json_object(args.image_env_file, "image environment")
    allowed = {
        "LUNARWING_WRAPPER_SHA256", "OPENCODE_DISABLE_AUTOUPDATE",
        "LUNARWING_REAL_OPENCODE", "OPENCODE_BIN",
    }
    if any(not isinstance(key, str) or key not in allowed for key in environment):
        raise ValueError("image environment file carries an unapproved key")
    if any(not isinstance(value, str) for value in environment.values()):
        raise ValueError("image environment values must be strings")
    return metadata, environment


def _argument_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lane", type=pathlib.Path, default=LANE_ROOT)
    parser.add_argument("--binary", type=pathlib.Path, default=None)
    parser.add_argument("--image-filesystem", action="store_true")
    parser.add_argument("--image-root", type=pathlib.Path, default=None)
    parser.add_argument("--image-metadata", type=pathlib.Path, default=None)
    parser.add_argument("--image-env-file", type=pathlib.Path, default=None)
    parser.add_argument("--config", default=None)
    parser.add_argument("--profile", choices=("opencode2", "opencode-v1"), default=None)
    return parser


def main() -> int:
    args = _argument_parser().parse_args()
    lane = args.lane
    if not lane.is_dir():
        print(f"FAIL: lane root {lane} is not a directory", file=sys.stderr)
        return 1
    profile = args.profile or ("opencode2" if lane.name.startswith("opencode2") else "opencode-v1")
    is_v2 = profile == "opencode2"
    try:
        image_metadata, image_environment = _out_of_band_inputs(args)
    except ValueError as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    if args.image_root is not None and not is_v2:
        print("FAIL: --image-root is supported only for the opencode2 profile", file=sys.stderr)
        return 1

    config_name = args.config or ("opencode2.json" if is_v2 else "opencode.json")
    if is_v2:
        check_flag_registry()
    check_config(lane, config_name, is_v2)
    check_entrypoint(lane, is_v2)
    # WI#1120: both profiles ship the unauthenticated health listener.
    check_health_bind(lane)
    if is_v2:
        check_split_launcher(lane)
        check_wrapper(lane)
        check_managed_policy(lane)
    if args.binary is not None:
        check_binary(args.binary)
    if args.image_filesystem:
        check_image_filesystem(
            lane, image_root=args.image_root, image_metadata=image_metadata
        )
        if is_v2:
            installed_policy = (
                args.image_root / "etc/opencode/opencode.json"
                if args.image_root is not None
                else MANAGED_POLICY_INSTALLED
            )
            check_installed_managed_policy(
                lane,
                installed_policy,
                parent_root=args.image_root,
                image_root=args.image_root,
                image_metadata=image_metadata,
            )
            if args.image_root is not None:
                check_installed_wrapper(
                    lane,
                    args.image_root / "usr/local/bin/opencode",
                    args.image_root / "usr/local/lib/opencode2/opencode",
                    check_path_resolution=False,
                    parent_root=args.image_root,
                    environ=image_environment,
                    image_root=args.image_root,
                    image_metadata=image_metadata,
                )
            else:
                check_installed_wrapper(lane)

    if failures:
        print(f"exposure policy: {len(failures)} check(s) FAILED for {lane}", file=sys.stderr)
        return 1
    print(f"exposure policy: all checks passed for {lane} (profile {profile})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
