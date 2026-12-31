#!/usr/bin/env python3
"""WI#357 control 8 — compile the OpenTunnel remote-access client out of the
pinned opencode build, fail-closed.

Runs in the image builder stage against the checked-out upstream tree (same
style as prepare_reproducible_build.py, which fails the build on drift):

- Historical pin predates the tunnel (v2.0.24): no module, no references, no
  @opentunnel dependencies — log and pass.
- Tunnel present (v2.0.26+): packages/cli/src/services/remote-tunnel.ts is
  replaced with a stub that fails closed (run/ensure die; hostname reports
  no tunnel so pairing degrades gracefully). The stub mirrors the v2.0.26
  export surface, re-verified against the real v2.7.0 tree
  (importers still use exactly run/ensure/hostname); if importers start
  using anything beyond it, or the module
  moves/renames (references remain but the expected path is gone), the build
  FAILS rather than silently shipping a live tunnel.
- After stubbing, no source file may still reference the @opentunnel
  packages (any quoted @opentunnel/* specifier: static, dynamic, require);
  the runtime stage separately asserts the built binary carries no relay
  markers (exposure_policy_assert.py --binary).

Scanned surface (run-79 EI-4): packages/{cli,server,schema,core}/src,
*.ts and *.tsx, with @opentunnel dependencies collected from every
packages/*/package.json. The runtime-stage binary marker scan remains the
backstop if upstream drifts past even this.

Second job, same stage and same fail-closed style (WI#609, !2398 ABE-2;
WI#947): the anchor for the wrapper's eight-negative feature-flag pin. The pin
is only as good as the pinned upstream source: an unknown OPENCODE_FLAGS entry
is ignored without a word, and upstream ships a feature by deleting its flag.
The build fails unless the parsed registry exactly equals REVIEWED_FLAGS, the
registry, resolver facade and resolver implementation match their reviewed
v2.7.0 digests, the removed aliases export/fallback stays absent, and the
two-statement Console watch gate and wiring counts still hold. This remains a
TEXT TRIPWIRE, necessary and not sufficient; the per-bump human re-read remains
part of checklist item 7.

Third job (WI#947): v2.4.2 removed `mcp_events` and made MCP event negotiation
unconditional. Replace the sole production connection's `events: true` with
`events: false`, after checking its exact call block, the client's declaration,
handler and exposed-stream gates, and the absence of another event-enabled
production connect call. Any drift fails before the tunnel is stubbed. `automations` is no longer
a flag either; the root-owned managed config handles that separate control.

Fourth job (WI#1312): v2.7.0 removed the `mcp_skills`, `identities` and
`litellm` flags, so the wrapper's negatives for them became silent no-ops and
upstream ships all three surfaces unconditionally. Each control is compiled out
at its own decision point, restoring v2.5.1's flag-off behaviour, and every
rewrite is anchored on the exact reviewed text: a moved, reshaped or duplicated
call site fails the build instead of shipping the surface open. A pin that
predates these surfaces has none of their files or references: log and pass, as
for the tunnel.

A pin that predates these surfaces has none of their files or references:
log and pass, as for the tunnel.

usage: compile_out_remote_tunnel.py [upstream repo root]
"""

from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import sys

SCAN_ROOTS = ("packages/cli/src", "packages/server/src", "packages/schema/src", "packages/core/src")
MODULE = pathlib.Path("packages/cli/src/services/remote-tunnel.ts")
CONTENT_MARKERS = ("opentunnel", "RemoteTunnel", "remote-tunnel")
# Any quoted @opentunnel/* package specifier: static `from "..."`, dynamic
# `import("...")`, and `require("...")` alike (run-79 EI-4).
OPENTUNNEL_PACKAGE_RE = re.compile(r"[\"']@opentunnel/[^\"']*[\"']")
IMPORTER_USE_RE = re.compile(r"\bRemoteTunnel\.(\w+)")

# The export surface importers may use; anything new fails the build until
# the stub is taught the new shape (drift is loud, never silent).
STUB_EXPORTS = ("run", "ensure", "hostname")

STUB = '''\
export * as RemoteTunnel from "./remote-tunnel"

// LUNARWING WI#357 — OpenTunnel remote access is compiled out of this worker
// image. LunarWing owns every public exposure path (ic/src/tunnel); workers
// must never self-expose, and the hosted opentunnel.xyz relay has no
// self-host option. Every entry point of the real module fails closed:
// run/ensure die with a named error (they only execute in service mode,
// which this image refuses outright), and hostname reports "no tunnel" so
// the pair handler degrades to its local behavior.
import { Effect } from "effect"

const disabled = Effect.die(
  new Error(
    "OpenTunnel remote access is compiled out of this LunarWing worker image (WI#357): " +
      "workers must never self-expose; use the daemon's tunnel instead",
  ),
)

export const run = (_input: {
  readonly route: string
  readonly target: string
  readonly onURL: (url: string | undefined) => void
}) => disabled

export const ensure = () => disabled

export const hostname = (_route: string) => Effect.succeed(undefined as string | undefined)
'''


# ── WI#609 ABE-2: anchor for the wrapper's OPENCODE_FLAGS pin ───────────────
FLAG_REGISTRY = pathlib.Path("packages/schema/src/config/flag.ts")
FLAG_FACADE = pathlib.Path("packages/core/src/flag.ts")
FLAG_RESOLVER = pathlib.Path("packages/core/src/flag/resolve.ts")
CONSOLE_PLUGIN = pathlib.Path("packages/core/src/plugin/provider/opencode.ts")
MCP_CONNECTION = pathlib.Path("packages/core/src/mcp/connection.ts")
MCP_CLIENT = pathlib.Path("packages/core/src/mcp/client.ts")
# Any of these anywhere in the checkout means the pin has a flag or Console
# watch surface, so the three files above must be where and what we expect.
FLAG_SURFACE_MARKERS = ("OPENCODE_FLAGS", "console_watch")
PINNED_OFF_FLAG = "console_watches"
# The complete v2.7.0 registry, reviewed by hand at 0bca64a0. Keep identical
# to exposure_policy_assert.py; its suite and this suite both check the copy.
# v2.7.0 removed six keys (compaction_jobs, env_secrets, identities, litellm,
# mcp_skills, opencode_api) and added six (bifrost, portkey, session_asset,
# side_threads, sidebar_multi_select, tool_updates). The three removed keys the
# wrapper pinned off are compiled out below; `opencode_api` is a permission
# action now and `compaction_jobs` keeps its upstream default. A removed flag
# must not remain as a silent wrapper negative.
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
REGISTRY_BLOCK_RE = re.compile(r"export const registry = \{(.*?)\n\} as const", re.S)
REGISTRY_KEY_RE = re.compile(r"^  ([A-Za-z_][A-Za-z0-9_]*):", re.M)
REGISTRY_ALIAS_RE = re.compile(r"\bexport\s+const\s+aliases\b")
# THIS ANCHOR IS A TEXT TRIPWIRE, NECESSARY AND NOT SUFFICIENT. It fails the
# build when the pinned source no longer holds the exact text this review
# read: the whole-file digests of the two flag files below, the
# two-statement watch gate, and the counts of files that name the watch
# wiring. It does not prove the pin holds; the per-bump human re-read of the
# flag code (bump checklist item 7) remains the decision. Success means
# "anchor text unchanged", nothing more.
FLAG_FILE_DIGESTS = {
    "packages/core/src/flag.ts": "f1f55f452b3fd8975da765b05aa2ae253676d39c9dffeb84ef8b1465467540ed",
    "packages/core/src/flag/resolve.ts": "9c960d9930e663721c10044a2c5836df8e874ca41ed0dfa3fae7eefeca63bd46",
    "packages/schema/src/config/flag.ts": "721936173eac153e8fd1dc70db474700bc80890fc1d7f3ced62f790432654f0d",
}
# The gate in the Console plugin: the first line computes `watching` from the
# flag; the second line is its only use.
WATCH_GATE_LINES = (
    'const watching = allowed && next.remote?.watches === true && (yield* flags.enabled("console_watches"))',
    "yield* syncWatches(watching ? next.connection : undefined)",
)
# Counts of scanned files that name the watch wiring at v2.7.0: the Console
# plugin, watches and artifacts files name `OpencodeWatches`. One scanned
# source uses the literal `Flag.Overrides` access form: the server machine
# handler (packages/server/src/handlers/machine.ts) READS the ambient override
# reference to resolve the `machines` flag, so the wrapper's pinned-off value
# is honoured there; it does not provide an override. The facade re-export and
# the resolver's "@opencode/Flag/Overrides" string are covered by their digests.
WATCH_FILE_COUNTS = {"OpencodeWatches": 3, "Flag.Overrides": 1}

MCP_CONNECT_BLOCK = '''\
      const opened = yield* McpClient.connect({
              ...input.spec,
              server: input.spec.name,
              authProvider,
              elicitation: input.elicitation,
              roots: !input.shared,
              events: true,
            }).pipe(
'''
MCP_DISABLED_CONNECT_BLOCK = MCP_CONNECT_BLOCK.replace(
    "              events: true,",
    "              // LUNARWING WI#947: workers do not declare or subscribe to MCP events.\n"
    "              events: false,",
)
MCP_CLIENT_EVENT_ANCHORS = (
    "...(options.events ? { [EVENTS]: {} } : {})",
    "if (options.events) {",
    "options.events && client.getProtocolEra() === \"modern\" && "
    "client.getServerCapabilities()?.extensions?.[EVENTS]",
)

# ── WI#1312: the three controls v2.7.0 unflagged ────────────────────────────
# v2.5.1 gated MCP skills, configured identities and LiteLLM sign-in behind
# registry flags the wrapper pinned off. v2.7.0 removed all three flags and
# ships the features unconditionally, so the wrapper's negatives became silent
# no-ops (upstream ignores an unknown OPENCODE_FLAGS entry). Each control is
# therefore compiled out at its own decision point, restoring v2.5.1's
# flag-off behaviour, and every rewrite is anchored on the exact reviewed text:
# a moved or reshaped call site fails the build instead of shipping open.
MCP_INDEX = pathlib.Path("packages/core/src/mcp/index.ts")
IDENTITY = pathlib.Path("packages/core/src/identity.ts")
IDENTITY_PLUGIN = pathlib.Path("packages/core/src/config/plugin/identity.ts")
CONFIG_PROVIDER_PLUGIN = pathlib.Path("packages/core/src/config/plugin/provider.ts")
FOLD_PROVIDER = pathlib.Path("packages/core/src/plugin/provider/configured.ts")
LITELLM_PLUGIN = pathlib.Path("packages/core/src/plugin/provider/litellm.ts")

# (path, reviewed text, compiled-out text). Every `reviewed` string must occur
# exactly once in the scanned tree, so a new call site fails the build.
UNFLAGGED_CONTROL_REWRITES = (
    # mcp_skills: the configured connection and the attach fallback both pass
    # `skills: true`, which makes the client declare the SEP-2640 skills
    # extension and list a remote server's skill files as instructions.
    (
        MCP_INDEX,
        "                clientInfo: options?.clientInfo,\n"
        "                skills: true,\n"
        "                apps,\n",
        "                clientInfo: options?.clientInfo,\n"
        "                // LUNARWING WI#1312: the mcp_skills flag is gone at v2.7.0;\n"
        "                // workers do not load skills an MCP server offers.\n"
        "                skills: false,\n"
        "                apps,\n",
    ),
    (
        MCP_INDEX,
        "          clientInfo: options?.clientInfo,\n"
        "          skills: true,\n"
        "        }).pipe(\n",
        "          clientInfo: options?.clientInfo,\n"
        "          // LUNARWING WI#1312: the mcp_skills flag is gone at v2.7.0;\n"
        "          // workers do not load skills an MCP server offers.\n"
        "          skills: false,\n"
        "        }).pipe(\n",
    ),
    # mcp_skills: a listing saved before this control existed must not restore
    # an MCP server's skills either.
    (
        MCP_INDEX,
        "          if (saved.skills.length === 0) return { tools: saved.tools, instructions: saved.instructions, skills: [] }\n"
        "          const { McpClient } = yield* Effect.promise(() => import(\"./client.js\"))\n"
        "          return { tools: saved.tools, instructions: saved.instructions, skills: McpClient.decodeSkills(saved.skills) }\n",
        "          // LUNARWING WI#1312: the mcp_skills flag is gone at v2.7.0; a listing\n"
        "          // saved before this control existed must not restore skills either.\n"
        "          return { tools: saved.tools, instructions: saved.instructions, skills: [] }\n",
    ),
    # identities: the service never resolves a configured identity, so no
    # provider or remote MCP server can name one and send its token.
    (
        IDENTITY,
        "export const configured = (entries: readonly Entry[]): Record<string, ConfigIdentity.Info> =>\n"
        "  Object.assign({}, ...entries.flatMap((entry) => (entry.type === \"document\" ? [entry.info.identities ?? {}] : [])))\n",
        "// LUNARWING WI#1312: the identities flag is gone at v2.7.0; no configured\n"
        "// identity is ever resolved, so no token is fetched or sent.\n"
        "export const configured = (_entries: readonly Entry[]): Record<string, ConfigIdentity.Info> => ({})\n",
    ),
    # identities: `{identity:<id>}` in a header value is left as written.
    (
        IDENTITY,
        "export const referenced = (headers: Readonly<Record<string, string>> | undefined) =>\n"
        "  new Set(Object.values(headers ?? {}).flatMap((value) => Array.from(value.matchAll(PLACEHOLDER), (m) => m[1])))\n",
        "// LUNARWING WI#1312: no identity is referenced, so a `{identity:<id>}`\n"
        "// placeholder in a header value is never filled in.\n"
        "export const referenced = (_headers: Readonly<Record<string, string>> | undefined) => new Set<string>()\n",
    ),
    # identities: a provider that names an identity keeps its own key method.
    (
        CONFIG_PROVIDER_PLUGIN,
        "        if (provider.identity && !integrations.get(integrationID)) continue\n",
        "        // LUNARWING WI#1312: the identities flag is gone at v2.7.0; a provider\n"
        "        // that names one keeps its own key method (v2.5.1 flag-off behaviour).\n"
        "        if (false && provider.identity && !integrations.get(integrationID)) continue\n",
    ),
    # identities: no provider records the identity it names.
    (
        CONFIG_PROVIDER_PLUGIN,
        "        const named = item.identity\n"
        "        if (named)\n",
        "        // LUNARWING WI#1312: the identities flag is gone at v2.7.0; no provider\n"
        "        // records the identity it names.\n"
        "        const named = false ? item.identity : undefined\n"
        "        if (named)\n",
    ),
    # identities: the folded provider config carries no identity.
    (
        FOLD_PROVIDER,
        "    identity: items.findLast((item) => item.identity)?.identity,\n",
        "    // LUNARWING WI#1312: the identities flag is gone at v2.7.0; the folded\n"
        "    // provider config never carries an identity.\n"
        "    identity: undefined as string | undefined,\n",
    ),
    # identities: a remote MCP server never signs in with a named identity.
    (
        MCP_INDEX,
        "      const identityOf = (config: Mcp.ServerConfig | undefined) =>\n"
        "        config?.type === \"remote\" && config.identity ? config.identity : undefined\n",
        "      // LUNARWING WI#1312: the identities flag is gone at v2.7.0; a remote MCP\n"
        "      // server never signs in with a named identity (v2.5.1 flag-off behaviour).\n"
        "      const identityOf = (_config: Mcp.ServerConfig | undefined) => undefined\n",
    ),
)

# The identity config plugin is replaced whole by a no-op that registers no
# identity integration and no "Sign in with <identity>" method, and so is the
# LiteLLM plugin. Both reviewed files are anchored by digest, so any upstream
# change fails the build instead of being half-rewritten.
# The identity config plugin and the LiteLLM plugin are replaced whole by no-op
# stubs: v2.5.1 with the flag off registered no identity integration and no
# "Sign in with <identity>" method, and returned before the LiteLLM plugin body
# ran, so LiteLLM was not offered in /connect. Each reviewed file is anchored by
# its head text and by the exact set of names it exports, so an upstream change
# to either file fails the build instead of being half-rewritten, and a second
# export that other modules import can never be dropped silently.
PLUGIN_STUBS = (
    (
        IDENTITY_PLUGIN,
        'export * as ConfigIdentityPlugin from "./identity.js"\n'
        "\n"
        'import { define } from "@opencode/plugin/effect/plugin"\n'
        'import { Effect } from "effect"\n'
        'import { FetchHttpClient } from "effect/http"\n'
        'import { Config } from "../../config.js"\n'
        'import { Identity } from "../../identity.js"\n'
        'import { Integration } from "../../integration.js"\n'
        'import { ConfigEntryObserver } from "./entry-observer.js"\n',
        frozenset({"ConfigIdentityPlugin", "Plugin"}),
        """\
export * as ConfigIdentityPlugin from "./identity.js"

import { define } from "@opencode/plugin/effect/plugin"
import { Effect } from "effect"

// LUNARWING WI#1312: the identities flag is gone at v2.7.0. v2.5.1 with the flag
// off registered no identity integration and no "Sign in with <identity>"
// method; this plugin used to add both, so it now does nothing.
export const Plugin = define({
  id: "opencode.config.identity",
  effect: Effect.fn(function* (_ctx) {}),
})
""",
    ),
    (
        LITELLM_PLUGIN,
        "export const LiteLLMPlugin = define({\n"
        '  id: "opencode.provider.litellm",\n'
        "  effect: Effect.fn(function* (ctx) {\n"
        "    const config = yield* Effect.serviceOption(Config.Service)\n",
        frozenset({"LiteLLMPlugin"}),
        """\
import { define } from "@opencode/plugin/effect/plugin"
import { Effect } from "effect"

// LUNARWING WI#1312: the litellm flag is gone at v2.7.0. v2.5.1 with the flag off
// returned before this plugin's body ran, so workers never offered LiteLLM in
// /connect, signed in to a proxy, or loaded the models it allows; it now does
// nothing.
export const LiteLLMPlugin = define({
  id: "opencode.provider.litellm",
  effect: Effect.fn(function* (_ctx) {}),
})
""",
    ),
)
EXPORT_DECL_RE = re.compile(
    r"^export (?:\* as (\w+) from|(?:const|let|var|function\*?|class|interface|type|enum) (\w+))",
    re.M,
)
EXPORT_LIST_RE = re.compile(r"^export \{([^}]*)\}", re.M)
EXPORT_DEFAULT_RE = re.compile(r"^export default\b", re.M)


def exported_names(text: str) -> set[str]:
    """The names a module exports at its top level, in every export form."""
    names = {namespace or name for namespace, name in EXPORT_DECL_RE.findall(text)}
    for listed in EXPORT_LIST_RE.findall(text):
        for item in listed.split(","):
            parts = item.replace("type ", "").split()
            if parts:
                names.add(parts[-1])
    if EXPORT_DEFAULT_RE.search(text):
        names.add("default")
    return names


# Markers of the three unflagged surfaces that must not survive anywhere in the
# scanned tree once the controls are compiled out: a second site upstream adds
# later fails the build instead of shipping open.
UNFLAGGED_CONTROL_MARKERS = (
    # The MCP client only declares the SEP-2640 skills extension for this.
    "skills: true",
    # Registers an identity integration (the "Sign in with <identity>" surface).
    "editor.identity(",
    # LiteLLM's browser sign-in discovery endpoint.
    "/.well-known/litellm-cli-auth",
)


def fail(message: str) -> "SystemExit":
    print(f"FATAL: {message}", file=sys.stderr)
    return SystemExit(1)


def _flag_surface_files(root: pathlib.Path) -> list[pathlib.Path]:
    """Every text-ish file in the checkout, skipping dependency trees. The
    early-pass decision needs the whole tree: a Console plugin moved out of
    packages/*/src must not hide a live watch surface."""
    paths: list[pathlib.Path] = []
    for directory, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(name for name in dirnames if name not in ("node_modules", ".git"))
        for filename in filenames:
            if filename.endswith((".ts", ".tsx", ".js", ".mjs", ".cjs", ".json")):
                paths.append(pathlib.Path(directory) / filename)
    return paths


def _registry_diagnosis(path: pathlib.Path) -> str:
    """A human-readable hint about WHY the registry differs, for the bump
    entry. It is a hint, not a verdict: the digest mismatch above is the
    failure."""
    try:
        text = path.read_text(encoding="utf-8")
    except OSError:
        return "the flag registry could not be read"
    block = REGISTRY_BLOCK_RE.search(text)
    if block is None:
        return "the flag registry no longer declares 'export const registry = {…} as const'"
    registry = sorted(REGISTRY_KEY_RE.findall(block.group(1)))
    added = sorted(set(registry) - set(REVIEWED_FLAGS))
    removed = sorted(set(REVIEWED_FLAGS) - set(registry))
    if PINNED_OFF_FLAG in removed:
        return (
            f"registry keys: new: {added or 'none'}, gone: {removed} — "
            "this pin may predate the flag, or upstream may have shipped the feature; "
            "decide which in the bump entry"
        )
    return f"registry keys: new: {added or 'none'}, gone: {removed or 'none'}"


def check_flag_pin_anchor(root: pathlib.Path, sources: dict[pathlib.Path, str]) -> None:
    """Tripwire for the wrapper's OPENCODE_FLAGS pin (see the module docstring):
    fail the build when the reviewed text of the flag files, the watch gate or
    the name counts no longer holds."""
    files = {
        name: root / name
        for name in (FLAG_REGISTRY, FLAG_FACADE, FLAG_RESOLVER, CONSOLE_PLUGIN)
    }
    surface = sorted(
        str(path.relative_to(root))
        for path in _flag_surface_files(root)
        if any(
            marker in path.read_text(encoding="utf-8", errors="replace")
            for marker in FLAG_SURFACE_MARKERS
        )
    )
    if not surface and not any(path.is_file() for path in files.values()):
        print("compile_out_remote_tunnel: pin has no feature-flag surface; no flag pin to anchor")
        return
    missing = [str(name) for name, path in files.items() if not path.is_file()]
    if missing:
        raise fail(
            f"feature-flag or Console watch code exists ({surface[:5] or 'none'}) but {missing} "
            "is gone — upstream moved the flag registry, the resolver or the Console plugin; "
            "the wrapper's OPENCODE_FLAGS pin is unverified, update this anchor before bumping"
        )

    registry_text = files[FLAG_REGISTRY].read_text(encoding="utf-8")
    if REGISTRY_ALIAS_RE.search(registry_text) or any(
        "ConfigFlag.aliases" in files[path].read_text(encoding="utf-8")
        for path in (FLAG_FACADE, FLAG_RESOLVER)
    ):
        raise fail("v2.7.0 must not reintroduce the removed flag aliases export or resolver fallback")

    for relative, expected in FLAG_FILE_DIGESTS.items():
        actual = hashlib.sha256((root / relative).read_bytes()).hexdigest()
        if actual != expected:
            raise fail(
                f"{relative} differs from the reviewed v2.7.0 text — the wrapper's "
                "OPENCODE_FLAGS pin is unverified for this source; re-read the flag code and "
                f"update this anchor in the same commit (checklist item 7). "
                f"{_registry_diagnosis(files[FLAG_REGISTRY])}"
            )

    registry_block = REGISTRY_BLOCK_RE.search(registry_text)
    if registry_block is None:
        raise fail(f"{FLAG_REGISTRY} no longer declares the reviewed registry block")
    registry = tuple(sorted(REGISTRY_KEY_RE.findall(registry_block.group(1))))
    if registry != REVIEWED_FLAGS:
        raise fail(
            f"parsed v2.7.0 registry {list(registry)} differs from REVIEWED_FLAGS "
            f"{list(REVIEWED_FLAGS)} — update both policy checkers only after review"
        )
    plugin_lines = [
        line.strip()
        for line in files[CONSOLE_PLUGIN].read_text(encoding="utf-8").splitlines()
    ]
    gated_calls = [line for line in plugin_lines if "syncWatches(watching" in line]
    all_calls = [line for line in plugin_lines if "syncWatches(" in line]
    if (
        WATCH_GATE_LINES not in list(zip(plugin_lines, plugin_lines[1:]))
        or len(gated_calls) != 1
        or len(all_calls) != 1
    ):
        raise fail(
            f"{CONSOLE_PLUGIN} no longer starts the watches on flags.enabled(\"{PINNED_OFF_FLAG}\") "
            "as its only call site — the wrapper's pin may not gate the Console event watches "
            "any more (WI#609)"
        )

    drifted_counts = {
        name: sum(1 for text in sources.values() if name in text)
        for name, expected in WATCH_FILE_COUNTS.items()
        if sum(1 for text in sources.values() if name in text) != expected
    }
    if drifted_counts:
        raise fail(
            "the files that name the watch wiring changed — "
            + "; ".join(
                f"{name}: {count} file(s), reviewed {WATCH_FILE_COUNTS[name]}"
                for name, count in drifted_counts.items()
            )
            + " — a new watches starter or overrides provider defeats the wrapper's pin (WI#609)"
        )

    print("compile_out_remote_tunnel: v2.7.0 flag registry and pin anchors match")


def compile_out_mcp_events(root: pathlib.Path, sources: dict[pathlib.Path, str]) -> None:
    """Disable the unconditional v2.7.0 MCP event extension, fail closed."""
    connection = root / MCP_CONNECTION
    client = root / MCP_CLIENT
    markers = ("McpEventTools", "events/stream", "McpClient.connect(")
    surface = any(marker in text for text in sources.values() for marker in markers)
    if not connection.is_file() and not client.is_file() and not surface:
        print("compile_out_remote_tunnel: pin has no MCP event surface; nothing to disable")
        return
    missing = [str(path) for path in (MCP_CONNECTION, MCP_CLIENT) if not (root / path).is_file()]
    if missing:
        raise fail(f"MCP event code exists but {missing} is gone — review the moved control (WI#947)")

    connection_text = sources[connection]
    client_text = sources[client]
    event_enabled_calls = sum(text.count("events: true,") for text in sources.values())
    if event_enabled_calls != 1 or connection_text.count(MCP_CONNECT_BLOCK) != 1:
        raise fail(
            f"{MCP_CONNECTION} no longer has the sole reviewed v2.7.0 event-enabled connect "
            f"block (events=true calls: {event_enabled_calls}) — refusing to leave negotiation on"
        )
    drifted = [anchor for anchor in MCP_CLIENT_EVENT_ANCHORS if client_text.count(anchor) != 1]
    if drifted:
        raise fail(
            f"{MCP_CLIENT} MCP event declaration/handler/stream gates drifted {drifted} — "
            "the events=false compile-out is unverified (WI#947)"
        )

    disabled = connection_text.replace(MCP_CONNECT_BLOCK, MCP_DISABLED_CONNECT_BLOCK)
    if disabled.count("events: false,") != 1 or "events: true," in disabled:
        raise fail("internal error: the MCP event compile-out did not produce one events=false")
    connection.write_text(disabled, encoding="utf-8")
    print(f"compile_out_remote_tunnel: disabled MCP events in {MCP_CONNECTION}")


def compile_out_unflagged_controls(root: pathlib.Path, sources: dict[pathlib.Path, str]) -> None:
    """WI#1312: compile out the three surfaces v2.7.0 unflagged, fail closed.

    v2.5.1 gated MCP skills, configured identities and LiteLLM sign-in behind
    registry flags the wrapper pinned off. v2.7.0 removed all three flags and
    ships the features unconditionally, so the wrapper's negatives became
    silent no-ops (upstream ignores an unknown OPENCODE_FLAGS entry). Each
    control is compiled out at its own decision point, restoring v2.5.1's
    flag-off behaviour.

    Every rewrite is anchored on the exact reviewed text and must match
    exactly once, so a moved, reshaped or duplicated call site fails the build
    instead of shipping the surface open. A pin that predates these surfaces
    has none of their files or references: log and pass, as for the tunnel.
    """
    control_paths = {path for path, _, _ in UNFLAGGED_CONTROL_REWRITES} | {
        path for path, _, _, _ in PLUGIN_STUBS
    }
    if not any((root / path).is_file() for path in control_paths):
        print("compile_out_remote_tunnel: pin has no unflagged v2.7.0 control surface; nothing to compile out")
        return
    missing = sorted(str(path) for path in control_paths if not (root / path).is_file())
    if missing:
        raise fail(
            f"unflagged v2.7.0 control code exists but {missing} is gone — upstream moved a "
            "reviewed decision point; the equivalent worker restriction is unverified (WI#1312)"
        )

    # scan_sources() keys are root-joined paths; look each control up by its
    # relative name so the lookup never depends on how the root was spelled.
    by_relative = {path.relative_to(root): text for path, text in sources.items()}
    patched = {path: by_relative[path] for path in control_paths}
    for path, reviewed, compiled in UNFLAGGED_CONTROL_REWRITES:
        if patched[path].count(reviewed) != 1:
            raise fail(
                f"{path} no longer holds the sole reviewed v2.7.0 text for a WI#1312 control — "
                "refusing to leave the unflagged surface open"
            )
        patched[path] = patched[path].replace(reviewed, compiled)
    for path, head, exports, stub in PLUGIN_STUBS:
        if patched[path].count(head) != 1:
            raise fail(
                f"{path} no longer holds the sole reviewed v2.7.0 head text — its compile-out "
                "is unverified for this source; re-read it and update this anchor in the same "
                "commit (WI#1312)"
            )
        actual = exported_names(patched[path])
        if actual != set(exports):
            raise fail(
                f"{path} no longer exports exactly {sorted(exports)} (found {sorted(actual)}) — "
                "the whole-file compile-out would drop an export other modules import; re-read "
                "it and update this anchor in the same commit (WI#1312)"
            )
        patched[path] = stub

    final = {
        path: patched.get(path.relative_to(root), text) for path, text in sources.items()
    }
    for marker in UNFLAGGED_CONTROL_MARKERS:
        leftover = sorted(str(path.relative_to(root)) for path, text in final.items() if marker in text)
        if leftover:
            raise fail(
                f"the WI#1312 compile-out left {marker!r} in {leftover} — a second site for a "
                "surface v2.7.0 unflagged; review it and extend this control before bumping"
            )

    for path, text in patched.items():
        (root / path).write_text(text, encoding="utf-8")
    print(
        "compile_out_remote_tunnel: compiled out the unflagged v2.7.0 MCP skills, "
        "configured identities and LiteLLM sign-in surfaces (WI#1312)"
    )


def scan_sources(root: pathlib.Path) -> dict[pathlib.Path, str]:
    files: dict[pathlib.Path, str] = {}
    for relative in SCAN_ROOTS:
        directory = root / relative
        if not directory.is_dir():
            raise fail(f"expected upstream source dir {relative} is missing — layout drift")
        for path in sorted(directory.rglob("*.ts")) + sorted(directory.rglob("*.tsx")):
            files[path] = path.read_text(encoding="utf-8", errors="replace")
    return files


def declared_tunnel_dependencies(root: pathlib.Path) -> list[str]:
    """@opentunnel deps from EVERY workspace manifest, not just the CLI's
    (run-79 EI-4: a moved module would declare its deps elsewhere)."""
    names: set[str] = set()
    for manifest in sorted((root / "packages").glob("*/package.json")):
        try:
            parsed = json.loads(manifest.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            raise fail(f"{manifest} does not parse — cannot audit OpenTunnel dependencies")
        dependencies = {**parsed.get("dependencies", {}), **parsed.get("devDependencies", {})}
        names.update(name for name in dependencies if "opentunnel" in name)
    if not (root / "packages" / "cli" / "package.json").is_file():
        raise fail("expected packages/cli/package.json is missing — layout drift")
    return sorted(names)


def main() -> None:
    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".").resolve()
    module = root / MODULE
    sources = scan_sources(root)

    check_flag_pin_anchor(root, sources)
    compile_out_mcp_events(root, sources)
    compile_out_unflagged_controls(root, sources)

    tunnel_deps = declared_tunnel_dependencies(root)

    referencing = {
        path: text
        for path, text in sources.items()
        if path != module and any(marker in text for marker in CONTENT_MARKERS)
    }

    if not module.is_file():
        if referencing or tunnel_deps:
            names = ", ".join(str(path.relative_to(root)) for path in referencing)
            raise fail(
                "OpenTunnel references exist but services/remote-tunnel.ts is gone "
                f"(deps: {tunnel_deps or 'none'}; files: {names or 'none'}) — upstream "
                "moved or renamed the tunnel module; update this guard before bumping"
            )
        print("compile_out_remote_tunnel: pin has no OpenTunnel surface; nothing to stub")
        return

    used = set()
    for text in referencing.values():
        used.update(IMPORTER_USE_RE.findall(text))
    unknown = sorted(used - set(STUB_EXPORTS))
    if unknown:
        raise fail(
            f"importers use RemoteTunnel.{unknown} beyond the stub's surface "
            f"{list(STUB_EXPORTS)} — teach the stub the new shape before building"
        )

    module.write_text(STUB, encoding="utf-8")
    print(f"compile_out_remote_tunnel: stubbed {MODULE} (importers use: {sorted(used) or 'none'})")

    leftovers = [
        str(path.relative_to(root))
        for path, text in scan_sources(root).items()
        if OPENTUNNEL_PACKAGE_RE.search(text)
    ]
    if leftovers:
        raise fail(
            f"@opentunnel imports remain after stubbing: {leftovers} — "
            "the tunnel client would still be bundled"
        )
    if tunnel_deps:
        print(
            f"compile_out_remote_tunnel: @opentunnel deps remain declared {tunnel_deps} "
            "but nothing imports them; the binary marker assertion proves they are not bundled"
        )


if __name__ == "__main__":
    main()
