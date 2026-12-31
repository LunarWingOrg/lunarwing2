#!/bin/sh
# opencode-exposure-guard.sh — WI#357: workers must never self-expose.
#
# Installed as /usr/local/bin/opencode in the worker image; the real pinned
# binary lives at /usr/local/lib/opencode2/opencode. LunarWing owns every
# public exposure path (ic/src/tunnel); the only legitimate instruction
# channel into this worker is the daemon's job dispatch -> the in-container
# bridge -> the opencode API on loopback. This wrapper refuses the upstream
# command surface that could break that rule.
#
# This is a NAIVE-USE guard, not a security boundary: the real binary stays
# executable by the agent uid (the entrypoint's own serve runs through this
# wrapper as that uid), so a deliberately obfuscated invocation (exec'ing
# the real binary path, os.execv, Bun.spawn) passes it. The boundary against
# a compromised agent is the deferred egress allowlist (WI#357 control 1).
#
# Every argv token is scanned (run-79 EI-2/EI-3, run-84 EU-2), because the
# CLI accepts global/root flags before the subcommand (--print-logs,
# --log-level=DEBUG, --auto, …) and serve accepts multiple --hostname
# values:
#
#   opencode service ...      service mode; v2.0.26+ couples it to the
#                             hosted OpenTunnel relay (no self-host option)
#   opencode pair ...         issues pairing links into the agent API
#   opencode serve --service  service mode via the serve flag
#   opencode ... --hostname <non-loopback>
#                             the worker's server must stay on loopback
#                             (every --hostname occurrence is checked)
#   opencode auth login <http(s) target>
#                             registers a "well-known" remote-config origin
#                             in the worker's own state (WI#750, upstream
#                             WellKnown.add). Its config document outranks
#                             the user and project layers, and its
#                             integration.use resource is the origin URL,
#                             which the managed `opencode*` deny does not
#                             match. Only an http:/https: target registers
#                             an origin, so `auth list`, `auth logout` and
#                             `auth login <integration-id|name>` still pass.
#
# `auth` and `login` may be separated by flags (with or without a separate
# value), so the scan does not assume `login` follows `auth` immediately: it
# stays in the "looking for login" state across any token that is not
# `login`, and only a literal `login` token turns the target scan on. A
# one-token lookahead would be desynced by `auth --log-level DEBUG login
# <url>`. Once `login` is seen, every remaining token is checked for an
# http:/https: scheme (case-insensitively): the target is positional, so it
# cannot hide behind a flag. The check skips control characters and spaces
# while it reads the start of the token, which covers everything upstream's
# URL parser ignores there (leading C0 controls and space; tab, line feed and
# carriage return anywhere): a leading space, tab or other control character
# and a tab, LF or CR inside the scheme are refused too, not only a token
# that starts with the bare scheme (WI#754). It uses shell built-ins only, so
# no state of PATH can switch it off. The scan errs toward refusing: a `run`
# prompt whose unquoted tokens happen to read `auth login <url>` is refused
# too.
#
# Everything else execs the real binary with its argv unchanged. Server-backed
# commands can spawn that binary without passing through this wrapper;
# entrypoint.sh resets service.json to disabled=true at boot so they default to
# private servers. The agent can rewrite that live config, so this is still a
# naive-use guard.
#
# One environment variable is forced on every start (WI#609, !2398 AAV-1;
# WI#785 AGN-2; WI#947; WI#984; WI#1312). OPENCODE_FLAGS pins off Console event
# watches, the Console artifact publisher, machine paths, home memory and
# per-project config overlays (the six from v2.4.2, minus MCP-provided skills),
# plus the v2.4.3 browser-stream tunnel and Code Mode agents, plus the v2.5.1
# surfaces that still have a flag (mcp_apps and codemode_repl), plus v2.7.0's
# provider sign-ins (portkey and bifrost) and session asset index. Machine
# paths can act on another machine's files and processes. Home memory and
# overlays add persistent instructions and configuration. browser_stream_tunnel
# is a remote-desktop relay the worker must not open for itself (WI#357).
# codemode_agents lets one script fan out nested jobs and model spend the lane
# did not request, mcp_apps is an MCP server's interactive app calling that
# server's tools, codemode_repl keeps Code Mode declarations across execute
# calls, and portkey/bifrost are alternative provider sign-in paths around the
# lane's own endpoint. A session asset listing starts syncing SQLite rows for
# that session. The route reads session_asset and all_flags from the server's
# base configuration, so a project setting alone cannot test this pin.
#
# v2.7.0 removed the mcp_skills, identities, litellm and env_secrets flags, so
# their negatives would be silent no-ops here (upstream ignores an unknown
# OPENCODE_FLAGS entry). MCP skills, configured identities and LiteLLM sign-in
# are therefore compiled out of the image at their own decision points
# (scripts/compile_out_remote_tunnel.py, WI#1312); env_secrets was removed
# upstream and nothing reads its table.
# Upstream resolves a flag from OPENCODE_FLAGS first (a comma-separated list),
# then from `experimental.<key>` in the highest-priority applicable config
# document that sets that key, then from all_flags in the highest-priority
# document that sets all_flags, then from the channel default. That document
# can be a project's own opencode.json in the task-writable workspace, so at
# v2.7.0 an unrelated project flag no longer suppresses an inherited global
# one; a leading `-` here still outranks both. This value keeps all twelve off
# whatever the caller's environment or a workspace file says. It replaces the
# inherited value instead of extending it: the lane runs with no flag opt-ins,
# so OPENCODE_FLAGS=all must not survive. An operator's own `-<key>` entries
# are dropped with it; the wrapper owns this variable.
#
# v2.4.2 removed `mcp_events` as a flag and made event negotiation
# unconditional, so the old negative is deliberately gone. The builder now
# compiles that negotiation to `events: false` instead. `automations` also
# stopped being a flag; the root-owned managed config pins it false above
# every workspace document. exposure_policy_assert.py rejects any negative
# that is absent from the reviewed v2.7.0 registry, so a future removal fails
# closed instead of becoming another silent no-op.
#
# What this does not cover: each pin gates only its own surface — not what a
# worker with a Console credential also takes from the Console with every pin
# off — Console-authored instructions, skills, providers, remote MCP servers,
# policies and the web-search selection (WI#665). Children the real binary
# spawns inherit the value, except a managed service started from a
# service.json that carries its own `env` map; the refusal of
# `opencode service` above and the entrypoint's boot-time reset of that file
# are the controls for that path. The builder stage fails the image when the
# reviewed text behind this pin stops holding
# (scripts/compile_out_remote_tunnel.py) — a text tripwire, not a proof.
#
# exposure_policy_assert.py requires the two lines at the end of this file to
# stay exactly as they are, unindented and last; REAL_OPENCODE (apart from its
# own assignment), exec and OPENCODE_FLAGS in no other code line; and the
# whole code body to match its reviewed digest.
set -eu

REAL_OPENCODE="${LUNARWING_REAL_OPENCODE:-/usr/local/lib/opencode2/opencode}"

refuse() {
  echo "opencode-exposure-guard: refused 'opencode $1': $2" >&2
  echo "Workers must never self-expose (WI#357); public paths go through the LunarWing daemon's tunnel." >&2
  exit 77
}

is_loopback() {
  case "$1" in
    127.0.0.1 | ::1 | localhost | "[::1]") return 0 ;;
    *) return 1 ;;
  esac
}

# Upstream decides whether a target registers a well-known origin with a URL
# parser (URL.canParse plus an http:/https: protocol test), and that parser
# trims leading and trailing C0 controls and space and drops tab, line feed
# and carriage return anywhere in its input. So ` https://…`, `\thttps://…`,
# `\001https://…` and `ht\ttps://…` are http(s) URLs to upstream (WI#754).
# Read the first six significant characters of the token, skipping every
# control character and space on the way, and match the scheme on those. That
# refuses a little more than upstream reads as a URL (a space inside the
# scheme, DEL in front), which is the safe direction.
#
# Shell built-ins only (!2536 AFL-1): an external program such as tr or sed
# is looked up through the caller's PATH, and a check that passes every token
# when one is missing fails open. Do not take the first character with
# ${rest%"${rest#?}"} either: that expansion is quadratic in dash for every
# token, so an ordinary long prompt would take minutes. One cost is left: each
# pass below copies the rest of the token, so a long run of skipped characters
# is slow (a token of 128 kB of spaces takes about half a minute under dash).
# Only the caller waits, and the verdict stays right.
is_http_url() {
  rest=$1
  lead=
  while [ "${#lead}" -lt 6 ]; do
    case "$rest" in
      [[:cntrl:]\ ]*) ;;
      [Hh]*) lead=${lead}h ;;
      [Tt]*) lead=${lead}t ;;
      [Pp]*) lead=${lead}p ;;
      [Ss]*) lead=${lead}s ;;
      :*) lead=${lead}: ;;
      *) break ;;
    esac
    rest=${rest#?}
  done
  case "$lead" in
    http:* | https:*) return 0 ;;
    *) return 1 ;;
  esac
}

want_host=0
want_login=0
in_login=0
for arg in "$@"; do
  if [ "$want_host" = 1 ]; then
    want_host=0
    is_loopback "$arg" || refuse "--hostname $arg" "the worker's opencode server must bind loopback only"
    continue
  fi
  if [ "$in_login" = 1 ]; then
    is_http_url "$arg" && refuse "auth login $arg" "well-known remote-config origins are disabled in LunarWing worker images"
  elif [ "$want_login" = 1 ]; then
    case "$arg" in
      login) want_login=0; in_login=1; continue ;;
    esac
  fi
  case "$arg" in
    service) refuse "service" "explicit service commands are disabled by the worker wrapper" ;;
    pair) refuse "pair" "pairing links are disabled in LunarWing worker images" ;;
    upgrade | update) refuse "$arg" "self-upgrade would install an unpinned upstream build outside the compile-out guard" ;;
    --service | --service=*) refuse "serve --service" "explicit service commands are disabled by the worker wrapper" ;;
    --hostname) want_host=1 ;;
    --hostname=*) is_loopback "${arg#--hostname=}" || refuse "--hostname ${arg#--hostname=}" "the worker's opencode server must bind loopback only" ;;
    auth) want_login=1 ;;
  esac
done
[ "$want_host" = 0 ] || refuse "--hostname" "missing value — the worker's opencode server must bind loopback only"

export OPENCODE_FLAGS="-console_watches,-artifacts,-machines,-home_memory,-project_overlay,-browser_stream_tunnel,-codemode_agents,-portkey,-bifrost,-mcp_apps,-codemode_repl,-session_asset"
exec "$REAL_OPENCODE" "$@"
