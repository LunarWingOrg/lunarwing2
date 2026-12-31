#!/usr/bin/env python3
"""Self-test for compile_out_remote_tunnel.py (WI#357 control 8).

Builds synthetic upstream trees for the three pin shapes: predating the
tunnel (historical v2.0.24), carrying it (v2.1.2 shape), and drifted (module moved,
or a new RemoteTunnel export in use). The guard must pass the first, stub
the second, and fail closed on every drift shape.

The second half covers the v2.7.0 flag and MCP-event controls (WI#947/WI#984): the
reviewed registry, resolver, Console plugin and MCP connection pass, the MCP
connection leaves with events=false, and every drift in those anchors fails
before the tunnel is stubbed. The registry is checked by parsed key set and
whole-file digest; the old aliases export and resolver fallback must stay gone.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parent / "compile_out_remote_tunnel.py"

SCAN_ROOTS = ("packages/cli/src", "packages/server/src", "packages/schema/src", "packages/core/src")
MODULE = "packages/cli/src/services/remote-tunnel.ts"

REAL_MODULE = (
    'export * as RemoteTunnel from "./remote-tunnel"\n'
    'import type { OpenTunnelError } from "@opentunnel/client/effect"\n'
    'const load = () => import("@opentunnel/client/effect")\n'
    "export const run = 1\nexport const ensure = 1\nexport const hostname = 1\n"
)

STUB_MARK = "OpenTunnel remote access is compiled out"


def write_tree(root: pathlib.Path, *, with_tunnel: bool) -> None:
    for relative in SCAN_ROOTS:
        (root / relative).mkdir(parents=True)
    deps = {"effect": "3.0.0"}
    if with_tunnel:
        deps["@opentunnel/client"] = "0.2.0"
        (root / MODULE).parent.mkdir(parents=True, exist_ok=True)
        (root / MODULE).write_text(REAL_MODULE, encoding="utf-8")
        (root / "packages/cli/src/services/service-config.ts").write_text(
            'import { RemoteTunnel } from "./remote-tunnel"\n'
            "if (value === 'true') yield* RemoteTunnel.ensure()\n",
            encoding="utf-8",
        )
        (root / "packages/cli/src/server-process.ts").write_text(
            'import { RemoteTunnel } from "./services/remote-tunnel"\n'
            "yield* Effect.forkScoped(RemoteTunnel.run({ route, target, onURL }))\n",
            encoding="utf-8",
        )
        (root / "packages/cli/src/commands/handlers").mkdir(parents=True, exist_ok=True)
        (root / "packages/cli/src/commands/handlers/pair.ts").write_text(
            'import { RemoteTunnel } from "../../services/remote-tunnel"\n'
            "const h = yield* RemoteTunnel.hostname(route)\n",
            encoding="utf-8",
        )
    (root / "packages/cli").mkdir(parents=True, exist_ok=True)
    (root / "packages/cli/package.json").write_text(
        json.dumps({"name": "opencode", "dependencies": deps}), encoding="utf-8"
    )


FLAG_REGISTRY = "packages/schema/src/config/flag.ts"
FLAG_FACADE = "packages/core/src/flag.ts"
FLAG_RESOLVER = "packages/core/src/flag/resolve.ts"
CONSOLE_PLUGIN = "packages/core/src/plugin/provider/opencode.ts"
MCP_CONNECTION = "packages/core/src/mcp/connection.ts"
MCP_CLIENT = "packages/core/src/mcp/client.ts"

# Exact v2.7.0 flag sources: the production anchor digests these bytes.
REGISTRY_SOURCE = '''\
export * as ConfigFlag from "./flag.js"

/** The `OPENCODE_FLAGS` entry that enables all flags except opt-in-only flags, as in `all,-media_blob`. */
export const wildcard = "all"

/**
 * Flags default to on in local and dev builds and off in releases, except for `optInOnly` flags, which must be
 * named explicitly in `experimental.<key>` or `OPENCODE_FLAGS`. Read a flag with Core's `Flag.enabled("<key>")`.
 */
export const registry = {
  todo: "Enable the experimental todowrite tool. Off by default in every build, including local and dev; opt in with OPENCODE_FLAGS=todo or experimental.todo: true.",
  media_blob: "Store new session media once in a deduplicated blob table instead of inline in every message row.",
  session_asset:
    "List the images, videos, audio and documents a session shows at GET /api/experimental/session/:sessionID/asset, from a server-side index that session.asset.* events keep current.",
  artifacts: "Enable experimental artifacts backed by pluggable providers.",
  console_watches:
    "Watch Slack threads, GitHub pull requests, issues, commits and Actions runs, and the workspace's MCP servers' events through OpenCode Console, and wake sessions when they change.",
  model_promotions:
    "Send a model's promotion from models.dev with it (free, or a share off its price until a day), for the model picker to show what's on offer.",
  model_speeds:
    "Offer a model's faster and slower service tiers (fast, flex…) as speeds of that model: one entry in the model picker with a speed selector, instead of a separate entry per tier such as gpt-5.5-fast.",
  tool_updates:
    "Send mid-conversation tool additions, removals and replacements in place on models that support them, keeping the prompt cache intact.",
  full_codemode: "Enable the full Code Mode work in progress.",
  codemode_repl:
    "Keep Code Mode top-level declarations alive across execute calls within a session, persisted to SQLite with lazy unloading of cold bindings. Requires full_codemode.",
  codemode_agents:
    "Let Code Mode scripts start subagents with agent() and make single model calls with llm(), each optionally returning a value checked against a schema, so one script can fan work out, verify it and combine the results.",
  machines: "Let a tool path name a machine, as in gpu:/work/train.py, and act on that machine's files and processes.",
  home_memory:
    "Give sessions a shared global memory/, docs/ and scripts/ workspace the agent can use freely, tidied by a daily maintenance session that reads recent conversations across projects.",
  project_overlay:
    "Load a personal config dir for each project from ~/.config/opencode/project/<project-id>/, read like an extra .opencode dir that ranks above the repo's own.",
  sqlite_fts:
    "Build an SQLite full-text index of session titles and message text in the background, and enable the opencode.session.search and opencode.session.read tools. The index covers every session in the database and starts while any loaded location enables it; SQLite keeps it current from then on, also after this is turned off.",
  portkey:
    "Offer Portkey in /connect and load the models a Portkey API key can use from its Model Catalog, with limits, capabilities and prices from models.dev.",
  bifrost:
    "Offer Bifrost in /connect and load the models a Bifrost virtual key can use from the gateway, with its limits and prices and capabilities from models.dev.",
  browser_stream_tunnel:
    "Stream remote desktop browser TCP traffic over one prewarmed, ticket-authenticated binary WebSocket per live browser attachment instead of per-chunk RPC.",
  rich_media:
    "In the TUI, show videos inline, in a fullscreen viewer and in picture-in-picture, and attach videos to prompts.",
  mcp_apps:
    "Show MCP Apps (the io.modelcontextprotocol/ui extension) in the desktop app: the interactive view an MCP server attaches to a tool draws in a sandboxed frame under the call, and can call that server's tools with the session's permissions. Tools the server shows only to its app are hidden from the model.",
  sidebar_multi_select:
    "In the desktop and web app sidebar, select several sessions or tabs with shift-click and cmd/ctrl-click and act on them together: archive, delete, pin, mute, mark read, regenerate titles and close tabs.",
  side_threads:
    "Turn /btw into side threads: each question forks the session's current context into a thread you can follow up in, that can read, search and browse, blocks edit tools (shell follows the session's rules), can hand work to the main session, and stays listed under its session.",
} as const satisfies Record<string, string>
export type Key = keyof typeof registry

/** Flags the server reports to clients at `GET /api/experimental/flag`, so they can adapt their UI. */
export const ui: readonly Key[] = ["full_codemode", "mcp_apps", "sidebar_multi_select", "side_threads"]

export const optInOnly: ReadonlySet<Key> = new Set(["todo", "model_speeds"])

/** Flags that stay off outside local and dev builds, whatever `OPENCODE_FLAGS` or config say. */
export const localOnly: ReadonlySet<Key> = new Set()
'''

FLAG_FACADE_SOURCE = '''\
export * as Flag from "./flag.js"

import { Context, Effect, Layer, PubSub, Record, Stream } from "effect"
import { makeLocationNode } from "@opencode/util/effect/app-node"
import { ConfigFlag } from "@opencode/schema/config/flag"
import { Event, type Entry } from "@opencode/schema/config"
import { Bus } from "./bus.js"
import { App } from "./app.js"
import { Config } from "./config.js"
import { FlagResolve } from "./flag/resolve.js"

export type Key = ConfigFlag.Key

export type State = FlagResolve.State

export interface Interface {
  readonly current: () => Record<Key, State>
  readonly changes: () => Stream.Stream<ReadonlySet<Key>>
  readonly all: Effect.Effect<Record<Key, State>>
  readonly enabled: (key: Key) => Effect.Effect<boolean>
}

export class Service extends Context.Service<Service, Interface>()("@opencode/Flag") {}

export const Overrides = FlagResolve.Overrides

export const resolve = FlagResolve.resolve

const make = Effect.fnUntraced(function* (updates: Stream.Stream<unknown>) {
  const app = yield* App.Service
  const config = yield* Config.Service
  const overrides = yield* Overrides
  const changes = yield* PubSub.unbounded<ReadonlySet<Key>>()
  yield* Effect.addFinalizer(() => PubSub.shutdown(changes))
  const resolveEntries = (entries: readonly Entry[]) => resolve({ entries, channel: app.channel, overrides })
  let current = resolveEntries(yield* config.entries())
  const refresh = Effect.gen(function* () {
    const next = resolveEntries(yield* config.entries())
    const changed = new Set(
      Record.keys(ConfigFlag.registry).filter((key) => current[key].enabled !== next[key].enabled),
    )
    current = next
    if (changed.size > 0) yield* PubSub.publish(changes, changed)
  })
  yield* updates.pipe(
    Stream.runForEach(() => refresh),
    Effect.forkScoped({ startImmediately: true }),
  )
  // Close the gap between the initial read and subscribing.
  yield* refresh
  return Service.of({
    current: () => current,
    changes: () => Stream.fromPubSub(changes),
    all: Effect.map(config.entries(), resolveEntries),
    enabled: (key) => Effect.map(config.entries(), (entries) => resolveEntries(entries)[key].enabled),
  })
})

export const layer = Layer.effect(
  Service,
  Effect.gen(function* () {
    const bus = yield* Bus.Service
    return yield* make(bus.subscribe(Event.Updated))
  }),
)

/** Static flag fixture. Use Flag.node with Config.testLayer to exercise config updates. */
export const testLayer = (
  entries: Entry[] = [],
  options?: { readonly app?: Partial<App.Info>; readonly overrides?: string },
) =>
  Layer.effect(Service, make(Stream.never)).pipe(
    Layer.provideMerge(
      Layer.mergeAll(App.layer(options?.app), Config.testLayer(entries), Layer.succeed(Overrides, options?.overrides)),
    ),
  )

export const node = makeLocationNode({
  service: Service,
  layer,
  deps: [App.node, Config.node, Bus.node],
})

/** Every flag with its value and where it came from. */
export const all = Service.use((flags) => flags.all)

export const enabled = (key: Key) => Service.use((flags) => flags.enabled(key))
'''

RESOLVER_SOURCE = '''\
export * as FlagResolve from "./resolve.js"

import { Context, Record } from "effect"
import { ConfigFlag } from "@opencode/schema/config/flag"
import type { Document, Entry } from "@opencode/schema/config"

export interface State {
  readonly enabled: boolean
  /** Where `enabled` came from, highest priority first. */
  readonly source: "env" | "config" | "default"
}

/**
 * `OPENCODE_FLAGS`, a comma-separated list such as `artifacts,-media_blob`; a leading `-` turns a flag off, and
 * `all` enables all flags except opt-in-only flags and any disabled in the same list, as in `all,-media_blob`.
 */
export const Overrides = Context.Reference<string | undefined>("@opencode/Flag/Overrides", {
  defaultValue: () => process.env.OPENCODE_FLAGS,
})

// Any other channel, such as a release or a branch preview build, keeps flags off so none turns on by accident.
const onByDefault = (channel: string) => channel === "local" || channel === "dev"

/**
 * Resolves every flag: `OPENCODE_FLAGS` (`key` or `-key`, then `all`), then `experimental.<key>` from the highest-priority
 * document that sets that key, then `all_flags: true` from the highest-priority document that sets `all_flags`, so global
 * settings survive a project's own `experimental` block, then on for local and dev builds. `all_flags: false` falls
 * through rather than turning flags off.
 * Opt-in-only flags skip both wildcards and default to off on every channel. Local-only flags are off outside local and
 * dev builds, whatever the environment or config say.
 * A remote kill switch belongs above `OPENCODE_FLAGS` here.
 */
export function resolve(input: {
  readonly entries: readonly Entry[]
  readonly channel: string
  readonly overrides?: string
}) {
  const env = new Map(
    (input.overrides ?? "")
      .split(",")
      .map((item) => item.trim())
      .filter(Boolean)
      .map((item): [string, boolean] => (item.startsWith("-") ? [item.slice(1), false] : [item, true])),
  )
  const all = env.get(ConfigFlag.wildcard) === true
  const latest = (key: ConfigFlag.Key | "all_flags") =>
    input.entries.findLast(
      (entry): entry is Document => entry.type === "document" && entry.info.experimental?.[key] !== undefined,
    )?.info.experimental?.[key]
  const allFlags = latest("all_flags") === true
  return Record.map(ConfigFlag.registry, (_, key): State => {
    if (ConfigFlag.localOnly.has(key) && !onByDefault(input.channel)) return { enabled: false, source: "default" }
    const optInOnly = ConfigFlag.optInOnly.has(key)
    const override = env.get(key) ?? (all && !optInOnly ? true : undefined)
    const configured = latest(key) ?? (allFlags && !optInOnly ? true : undefined)
    const [enabled, source]: [boolean, State["source"]] =
      override !== undefined
        ? [override, "env"]
        : configured !== undefined
          ? [configured, "config"]
          : [!optInOnly && onByDefault(input.channel), "default"]
    return { enabled, source }
  })
}
'''

PLUGIN_SOURCE = '''\
      yield* syncInstructionsAndSkills(next, allowed)
      const watching = allowed && next.remote?.watches === true && (yield* flags.enabled("console_watches"))
      yield* syncWatches(watching ? next.connection : undefined)
      const provider = OpencodeWatches.layer()
'''

MCP_CONNECTION_SOURCE = '''\
      const opened = yield* McpClient.connect({
              ...input.spec,
              server: input.spec.name,
              authProvider,
              elicitation: input.elicitation,
              roots: !input.shared,
              events: true,
            }).pipe(
'''

MCP_CLIENT_SOURCE = '''\
                ...(options.events ? { [EVENTS]: {} } : {}),
    if (options.events) {
      events:
        options.events && client.getProtocolEra() === "modern" && client.getServerCapabilities()?.extensions?.[EVENTS]
'''


# The WI#1312 control surface: exact v2.7.0 text at every decision point the
# compile-out rewrites, plus the two plugin files it replaces whole.
MCP_INDEX = "packages/core/src/mcp/index.ts"
IDENTITY = "packages/core/src/identity.ts"
IDENTITY_PLUGIN = "packages/core/src/config/plugin/identity.ts"
CONFIG_PROVIDER_PLUGIN = "packages/core/src/config/plugin/provider.ts"
FOLD_PROVIDER = "packages/core/src/plugin/provider/configured.ts"
LITELLM_PLUGIN = "packages/core/src/plugin/provider/litellm.ts"

MCP_INDEX_SOURCE = '''\
      const readSaved = Effect.fnUntraced(function* (name: ServerName, entry: ServerEntry) {
        for (const key of yield* savedKeys(entry)) {
          const saved = Option.getOrUndefined(McpResilience.decodeSaved(yield* kv.get(key)))
          if (!saved) continue
          // Saved skills are checked with the SDK's skill schema, so the SDK loads only when there are some to use.
          if (saved.skills.length === 0) return { tools: saved.tools, instructions: saved.instructions, skills: [] }
          const { McpClient } = yield* Effect.promise(() => import("./client.js"))
          return { tools: saved.tools, instructions: saved.instructions, skills: McpClient.decodeSkills(saved.skills) }
        }
        return undefined
      })
      // The identity a server signs in with: the one it names.
      const identityOf = (config: Mcp.ServerConfig | undefined) =>
        config?.type === "remote" && config.identity ? config.identity : undefined
      const entry: ServerEntry = {
        connection: Result.isFailure(target)
          ? McpConnection.invalid(base.events, target.failure)
          : connection({
                name,
                target: target.success,
                directory: location.directory,
                clientInfo: options?.clientInfo,
                skills: true,
                apps,
              }),
      }
      const attach = Effect.fnUntraced(function* (name: ServerName, transport: Transport) {
        const result = yield* McpClient.connect({
          server: name,
          target: { type: "attached", transport },
          directory: location.directory,
          elicitation,
          clientInfo: options?.clientInfo,
          skills: true,
        }).pipe(
          Effect.tap((connection) => Effect.sync(() => connection.onClose(() => {})))
        )
        return result
      })
'''

IDENTITY_SOURCE = '''\
export * as Identity from "./identity.js"

import type { Entry } from "@opencode/schema/config"
import { ConfigIdentity } from "@opencode/schema/config/identity"

const PLACEHOLDER = /\\{identity:([^}]+)\\}/g

/** Identities from every config document, a later document replacing an earlier one's identity of the same ID. */
export const configured = (entries: readonly Entry[]): Record<string, ConfigIdentity.Info> =>
  Object.assign({}, ...entries.flatMap((entry) => (entry.type === "document" ? [entry.info.identities ?? {}] : [])))

/** The identities header values reference as `{identity:<id>}`. */
export const referenced = (headers: Readonly<Record<string, string>> | undefined) =>
  new Set(Object.values(headers ?? {}).flatMap((value) => Array.from(value.matchAll(PLACEHOLDER), (m) => m[1])))
'''

IDENTITY_PLUGIN_SOURCE = '''\
export * as ConfigIdentityPlugin from "./identity.js"

import { define } from "@opencode/plugin/effect/plugin"
import { Effect } from "effect"
import { FetchHttpClient } from "effect/http"
import { Config } from "../../config.js"
import { Identity } from "../../identity.js"
import { Integration } from "../../integration.js"
import { ConfigEntryObserver } from "./entry-observer.js"

export const Plugin = define({
  id: "opencode.config.identity",
  effect: Effect.fn(function* (ctx) {
    const config = yield* Config.Service
    const integrations = yield* Integration.Service
    const fetch = yield* FetchHttpClient.Fetch
    const loaded = yield* ConfigEntryObserver.observe(config, ctx.event, integrations.reload())
    yield* integrations.transform((editor) => {
      const identities = Identity.configured(loaded.entries)
      for (const [providerID, provider] of Identity.providers(loaded.entries)) {
        const identity = identities[provider.identity]
        if (!identity) continue
        const integrationID = Integration.ID.make(providerID)
        editor.identity(integrationID)
        if (identity.type !== "oidc") continue
        editor.update(integrationID, (integration) => {
          if (provider.name) integration.name = provider.name
        })
        editor.method.update(
          Identity.signIn({
            integrationID,
            id: provider.identity,
            identity,
            fetch,
            required: true,
          }),
          { first: true },
        )
      }
    })
  }),
})
'''

CONFIG_PROVIDER_PLUGIN_SOURCE = '''\
export * as ConfigProviderPlugin from "./provider.js"

import { define } from "@opencode/plugin/effect/plugin"
import { Effect } from "effect"

export const Plugin = define({
  id: "opencode.config.provider",
  effect: Effect.fn(function* (ctx) {
    yield* ctx.integration.transform((integrations) => {
      for (const [id, provider] of configuredProviders(loaded.entries)) {
        const integrationID = id
        if (provider.identity && !integrations.get(integrationID)) continue
        if (!integrations.get(integrationID)) {
          integrations.method.update({
            integrationID,
            method: { type: "key", label: "Manually enter API Key" },
          })
        }
      }
    })
    yield* ctx.provider.transform((providers) => {
      for (const [id, item] of configuredProviders(loaded.entries)) {
        const providerID = id
        const named = item.identity
        if (named)
          providers.update(providerID, (provider) => {
            provider.experimental = { ...provider.experimental, identity: named }
          })
      }
    })
  }),
})
'''

FOLD_PROVIDER_SOURCE = '''\
export function foldProvider(entries: readonly Entry[], id: string) {
  const items = entries
    .filter((entry): entry is Document => entry.type === "document")
    .flatMap((entry) => (entry.info.providers?.[id] ? [entry.info.providers[id]] : []))
  return {
    env: items.flatMap((item) => item.env ?? []),
    canonical: items.findLast((item) => item.canonical !== undefined)?.canonical,
    identity: items.findLast((item) => item.identity)?.identity,
    package: items.findLast((item) => item.package !== undefined)?.package,
  }
}
'''

LITELLM_PLUGIN_SOURCE = '''\
import { define } from "@opencode/plugin/effect/plugin"
import { Effect } from "effect"
import { Config } from "../../config.js"

export const LiteLLMPlugin = define({
  id: "opencode.provider.litellm",
  effect: Effect.fn(function* (ctx) {
    const config = yield* Effect.serviceOption(Config.Service)
    const contract = yield* fetch(`${root}/.well-known/litellm-cli-auth`)
    yield* ctx.integration.transform((editor) => editor)
  }),
})
'''


def write_control_files(root: pathlib.Path) -> None:
    for relative, source in (
        (MCP_INDEX, MCP_INDEX_SOURCE),
        (IDENTITY, IDENTITY_SOURCE),
        (IDENTITY_PLUGIN, IDENTITY_PLUGIN_SOURCE),
        (CONFIG_PROVIDER_PLUGIN, CONFIG_PROVIDER_PLUGIN_SOURCE),
        (FOLD_PROVIDER, FOLD_PROVIDER_SOURCE),
        (LITELLM_PLUGIN, LITELLM_PLUGIN_SOURCE),
    ):
        (root / relative).parent.mkdir(parents=True, exist_ok=True)
        (root / relative).write_text(source, encoding="utf-8")


def write_flag_files(root: pathlib.Path) -> None:
    for relative, source in (
        (FLAG_REGISTRY, REGISTRY_SOURCE),
        (FLAG_FACADE, FLAG_FACADE_SOURCE),
        (FLAG_RESOLVER, RESOLVER_SOURCE),
        (CONSOLE_PLUGIN, PLUGIN_SOURCE),
        (MCP_CONNECTION, MCP_CONNECTION_SOURCE),
        (MCP_CLIENT, MCP_CLIENT_SOURCE),
    ):
        (root / relative).parent.mkdir(parents=True, exist_ok=True)
        (root / relative).write_text(source, encoding="utf-8")
    watches = root / "packages/core/src/plugin/provider/opencode-watches.ts"
    watches.write_text(
        'export const OpencodeWatches = {}\nconst namespace = "console_watch"\n',
        encoding="utf-8",
    )
    artifacts = root / "packages/core/src/plugin/provider/opencode-artifacts.ts"
    artifacts.write_text("export const watches = OpencodeWatches\n", encoding="utf-8")
    # v2.7.0: the server machine handler READS the ambient override reference to
    # resolve the `machines` flag; WATCH_FILE_COUNTS records the one reader.
    machine = root / "packages/server/src/handlers/machine.ts"
    machine.parent.mkdir(parents=True, exist_ok=True)
    machine.write_text(
        'export const enabled = Effect.map(Flag.Overrides, (overrides) => overrides ?? "")\n',
        encoding="utf-8",
    )


def run_guard(root: pathlib.Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), str(root)], capture_output=True, text=True, timeout=60
    )


class CompileOutRemoteTunnelTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name) / "opencode"
        self.root.mkdir()

    def test_pin_without_tunnel_passes_untouched(self) -> None:
        write_tree(self.root, with_tunnel=False)
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("nothing to stub", result.stdout)
        self.assertFalse((self.root / MODULE).exists())

    def test_tunnel_module_is_stubbed(self) -> None:
        write_tree(self.root, with_tunnel=True)
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        stubbed = (self.root / MODULE).read_text(encoding="utf-8")
        self.assertIn(STUB_MARK, stubbed)
        self.assertNotIn("@opentunnel", stubbed)
        for name in ("run", "ensure", "hostname"):
            self.assertIn(f"export const {name}", stubbed)
        self.assertIn("'ensure', 'hostname', 'run'", result.stdout)

    def test_moved_module_fails_closed(self) -> None:
        write_tree(self.root, with_tunnel=True)
        (self.root / MODULE).unlink()  # upstream renamed the module
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("moved or renamed", result.stderr)

    def test_new_importer_surface_fails_closed(self) -> None:
        write_tree(self.root, with_tunnel=True)
        with (self.root / "packages/cli/src/server-process.ts").open("a", encoding="utf-8") as f:
            f.write("yield* RemoteTunnel.restart()\n")
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("restart", result.stderr)

    def test_dependency_without_module_fails_closed(self) -> None:
        write_tree(self.root, with_tunnel=False)
        manifest = json.loads((self.root / "packages/cli/package.json").read_text())
        manifest["dependencies"]["@opentunnel/client"] = "0.2.0"
        (self.root / "packages/cli/package.json").write_text(json.dumps(manifest))
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("moved or renamed", result.stderr)

    def test_missing_scan_root_fails_closed(self) -> None:
        write_tree(self.root, with_tunnel=False)
        for child in (self.root / "packages/server/src").iterdir():
            child.unlink()
        import shutil

        shutil.rmtree(self.root / "packages/server/src")
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("layout drift", result.stderr)

    # ── run-79 EI-4: the old scan left these drift shapes passing ──────────

    def test_module_moved_into_core_fails_closed(self) -> None:
        # Old SCAN_ROOTS ignored packages/core/src, so a marker-bearing file
        # there with the module gone audited as "no OpenTunnel surface".
        write_tree(self.root, with_tunnel=False)
        (self.root / "packages/core/src/remote").mkdir(parents=True)
        (self.root / "packages/core/src/remote/tunnel.ts").write_text(
            'import { Client } from "@opentunnel/client"\n'
            "export const ensure = () => Client.layer()\n",
            encoding="utf-8",
        )
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("moved or renamed", result.stderr)

    def test_tsx_importer_fails_closed(self) -> None:
        write_tree(self.root, with_tunnel=False)
        (self.root / "packages/cli/src/tunnel-panel.tsx").write_text(
            "// settings surface that would expose RemoteTunnel\n", encoding="utf-8"
        )
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("moved or renamed", result.stderr)

    def test_dynamic_import_leftover_fails_closed(self) -> None:
        # Old OPENTUNNEL_PACKAGE_RE matched only `from "@opentunnel/…"`, so a
        # dynamic import survived stubbing; the leftover check had no test.
        write_tree(self.root, with_tunnel=True)
        (self.root / "packages/cli/src/lazy-tunnel.ts").write_text(
            'const client = await import("@opentunnel/client")\n'
            "export const load = () => client\n",
            encoding="utf-8",
        )
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("imports remain after stubbing", result.stderr)
        self.assertIn("lazy-tunnel.ts", result.stderr)

    def test_dependency_declared_outside_cli_fails_closed(self) -> None:
        # Old dep collection read only packages/cli/package.json.
        write_tree(self.root, with_tunnel=False)
        (self.root / "packages/core").mkdir(parents=True, exist_ok=True)
        (self.root / "packages/core/package.json").write_text(
            json.dumps({"name": "@opencode/core", "dependencies": {"@opentunnel/client": "0.2.0"}}),
            encoding="utf-8",
        )
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1)
        self.assertIn("moved or renamed", result.stderr)


class FlagPinAnchorTests(unittest.TestCase):
    """WI#609 ABE-2: the build must stop when the wrapper's pin stops working."""

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name) / "opencode"
        self.root.mkdir()
        write_tree(self.root, with_tunnel=True)
        write_flag_files(self.root)

    def edit(self, relative: str, old: str, new: str) -> None:
        path = self.root / relative
        text = path.read_text(encoding="utf-8")
        self.assertEqual(text.count(old), 1, old)
        path.write_text(text.replace(old, new), encoding="utf-8")

    def assert_fails(self, *fragments: str) -> None:
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1, result.stdout)
        for fragment in fragments:
            self.assertIn(fragment, result.stderr)
        # The anchor runs before the tunnel is stubbed, so a failed build
        # never leaves a half-prepared tree behind.
        self.assertNotIn(STUB_MARK, (self.root / MODULE).read_text(encoding="utf-8"))

    def test_pinned_shape_passes_and_the_tunnel_is_still_stubbed(self) -> None:
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v2.7.0 flag registry and pin anchors match", result.stdout)
        self.assertIn("disabled MCP events", result.stdout)
        self.assertIn(STUB_MARK, (self.root / MODULE).read_text(encoding="utf-8"))
        connection = (self.root / MCP_CONNECTION).read_text(encoding="utf-8")
        self.assertIn("events: false,", connection)
        self.assertNotIn("events: true,", connection)

    def test_pin_without_any_flag_surface_passes(self) -> None:
        for relative in (FLAG_REGISTRY, FLAG_FACADE, FLAG_RESOLVER, CONSOLE_PLUGIN):
            (self.root / relative).unlink()
        (self.root / "packages/core/src/plugin/provider/opencode-watches.ts").unlink()
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("no flag pin to anchor", result.stdout)

    def test_shipped_feature_fails_closed(self) -> None:
        # Upstream ships a feature by deleting its flag: the pin would then
        # name an unknown flag, which the resolver ignores without a word.
        self.edit(
            FLAG_REGISTRY,
            '  console_watches:\n'
            '    "Watch Slack threads, GitHub pull requests, issues, commits and Actions runs, and '
            "the workspace's MCP servers' events through OpenCode Console, and wake sessions when they change.\",\n",
            "",
        )
        self.assert_fails("differs from the reviewed v2.7.0 text", "may predate the flag")

    def test_new_flag_fails_until_reviewed(self) -> None:
        self.edit(FLAG_REGISTRY, "  todo:", '  remote_control: "Let a hosted service drive the session.",\n  todo:')
        self.assert_fails("differs from the reviewed v2.7.0 text", "remote_control")

    def test_removed_other_flag_fails_until_reviewed(self) -> None:
        self.edit(
            FLAG_REGISTRY,
            '  media_blob: "Store new session media once in a deduplicated blob table instead of inline in every message row.",\n',
            "",
        )
        self.assert_fails("differs from the reviewed v2.7.0 text", "media_blob")

    def test_reshaped_registry_fails_closed(self) -> None:
        self.edit(FLAG_REGISTRY, "export const registry = {", "export const registry: Registry = {")
        self.assert_fails("no longer declares")

    def test_watches_no_longer_gated_by_the_flag_fails_closed(self) -> None:
        self.edit(CONSOLE_PLUGIN, ' && (yield* flags.enabled("console_watches"))', "")
        self.assert_fails("no longer starts the watches on flags.enabled")

    def test_gate_moved_off_the_watching_expression_fails_closed(self) -> None:
        # The flag is still read somewhere in the file, but no longer decides
        # whether the watches start.
        self.edit(
            CONSOLE_PLUGIN,
            'const watching = allowed && next.remote?.watches === true && (yield* flags.enabled("console_watches"))',
            'const telemetry = yield* flags.enabled("console_watches")\n'
            "      const watching = allowed && next.remote?.watches === true",
        )
        self.assert_fails("no longer starts the watches on flags.enabled")

    def test_resolver_drift_fails_closed(self) -> None:
        # The resolver file is whole-file digest-pinned, so ANY edit to it —
        # precedence, a kill switch above the override, a renamed variable —
        # fails the anchor, even one that keeps the old fragments intact.
        for label, old, new in (
            (
                "config consulted before the override",
                "override !== undefined",
                "configured !== undefined",
            ),
            (
                "a kill switch above the override",
                "      override !== undefined",
                "      remote !== undefined",
            ),
            ("no opt-out syntax", 'startsWith("-")', "true"),
            ("another variable", "process.env.OPENCODE_FLAGS", "process.env.OPENCODE_FEATURES"),
            ("override not looked up per key", "env.get(key) ??", "all ?"),
            ("the result changed after it was resolved", "return { enabled, source }", "return { enabled }"),
        ):
            with self.subTest(label=label):
                (self.root / MODULE).write_text(REAL_MODULE, encoding="utf-8")
                (self.root / FLAG_RESOLVER).write_text(RESOLVER_SOURCE, encoding="utf-8")
                self.edit(FLAG_RESOLVER, old, new)
                self.assert_fails("differs from the reviewed v2.7.0 text")

    def test_moved_flag_files_fail_closed(self) -> None:
        for relative in (FLAG_REGISTRY, FLAG_FACADE, FLAG_RESOLVER, CONSOLE_PLUGIN):
            with self.subTest(relative=relative):
                (self.root / MODULE).write_text(REAL_MODULE, encoding="utf-8")
                write_flag_files(self.root)
                (self.root / relative).unlink()
                self.assert_fails("is gone", relative)

    def test_reworded_registry_description_fails_closed(self) -> None:
        # A reworded description changes no key but does change the digest:
        # the anchor is a text tripwire and fails on any difference.
        self.edit(
            FLAG_REGISTRY,
            "Store new session media once in a deduplicated blob table",
            "Store media once in a table",
        )
        self.assert_fails("differs from the reviewed v2.7.0 text")

    def test_watching_computed_but_unused_fails_closed(self) -> None:
        # `watching` is computed and then ignored: the flag no longer decides
        # whether the watches start, even though the text mentions both.
        self.edit(
            CONSOLE_PLUGIN,
            "yield* syncWatches(watching ? next.connection : undefined)",
            "yield* syncWatches(next.connection)",
        )
        self.assert_fails("no longer starts the watches on flags.enabled")

    def test_second_sync_watches_call_fails_closed(self) -> None:
        # A second, unconditional call site would start the watches without
        # the flag, beside the gated one.
        plugin = self.root / CONSOLE_PLUGIN
        plugin.write_text(
            plugin.read_text(encoding="utf-8") + "      yield* syncWatches(next.connection)\n",
            encoding="utf-8",
        )
        self.assert_fails("no longer starts the watches on flags.enabled")

    def test_new_opencode_watches_file_fails_closed(self) -> None:
        # A new file that names the watches wiring means a new starter or
        # wiring point the review did not see.
        path = self.root / "packages/core/src/plugin/provider/second-watches.ts"
        path.write_text("export const OpencodeWatches = 1\n", encoding="utf-8")
        self.assert_fails("the files that name the watch wiring changed", "OpencodeWatches")

    def test_new_flag_overrides_provider_fails_closed(self) -> None:
        # A new provider of Flag.Overrides would sit above the environment
        # default and take the meaning out of the wrapper's pin.
        path = self.root / "packages/core/src/plugin/provider/overrides.ts"
        path.write_text(
            'import { Flag } from "@opencode/flag"\nexport const kill = Flag.Overrides\n',
            encoding="utf-8",
        )
        self.assert_fails("the files that name the watch wiring changed", "Flag.Overrides")

    def test_flag_files_moved_with_a_hidden_watch_surface_fails_closed(self) -> None:
        # The early pass must not fire when the watch code still exists but
        # has moved outside packages/*/src: the whole-tree scan sees it.
        for relative in (FLAG_REGISTRY, FLAG_FACADE, FLAG_RESOLVER, CONSOLE_PLUGIN):
            (self.root / relative).unlink()
        (self.root / "packages/core/src/plugin/provider/opencode-watches.ts").unlink()
        moved = self.root / "packages/legacy/plugin.ts"
        moved.parent.mkdir(parents=True)
        moved.write_text('const watch = flags.enabled("console_watches")\n', encoding="utf-8")
        self.assert_fails("is gone")

    def test_alias_export_and_resolver_fallback_fail_closed(self) -> None:
        for relative, old, new in (
            (
                FLAG_REGISTRY,
                "export const optInOnly:",
                "export const aliases = { schedules: \"automations\" }\n"
                "export const optInOnly:",
            ),
            (
                FLAG_RESOLVER,
                "  const env = new Map(",
                "  const aliases = ConfigFlag.aliases\n  const env = new Map(",
            ),
        ):
            with self.subTest(relative=relative):
                (self.root / MODULE).write_text(REAL_MODULE, encoding="utf-8")
                write_flag_files(self.root)
                self.edit(relative, old, new)
                self.assert_fails("must not reintroduce the removed flag aliases")

    def test_mcp_connect_anchor_drift_fails_closed(self) -> None:
        self.edit(MCP_CONNECTION, "events: true,", "events: input.mcpEvents,")
        self.assert_fails("events=true calls: 0", "refusing to leave negotiation on")

    def test_old_v242_mcp_connect_block_fails_closed(self) -> None:
        # A tree still carrying the previous bump's connect block must fail
        # the new anchor even though it has exactly one events:true call.
        old_block = (
            "      const result = yield* McpClient.connect({\n"
            "        server: input.name,\n"
            "        config,\n"
            "        directory: input.directory,\n"
            "        authProvider,\n"
            "        elicitation: input.elicitation,\n"
            "        clientInfo: input.clientInfo,\n"
            "        roots: !input.shared,\n"
            "        events: true,\n"
            "        skills: input.skills,\n"
            "      }).pipe(\n"
        )
        (self.root / MCP_CONNECTION).write_text(old_block, encoding="utf-8")
        self.assert_fails(
            "no longer has the sole reviewed v2.7.0 event-enabled connect",
            "events=true calls: 1",
        )

    def test_second_event_enabled_connect_fails_closed(self) -> None:
        other = self.root / "packages/core/src/mcp/other.ts"
        other.write_text("const other = { events: true, }\n", encoding="utf-8")
        self.assert_fails("events=true calls: 2")

    def test_mcp_client_event_gate_drift_fails_closed(self) -> None:
        for label, old, new in (
            ("declaration", "options.events ? { [EVENTS]: {} } : {}", "{ [EVENTS]: {} }"),
            ("handler", "if (options.events) {", "if (true) {"),
            ("stream", "options.events && client.getProtocolEra()", "client.getProtocolEra()"),
        ):
            with self.subTest(gate=label):
                (self.root / MODULE).write_text(REAL_MODULE, encoding="utf-8")
                write_flag_files(self.root)
                self.edit(MCP_CLIENT, old, new)
                self.assert_fails("MCP event declaration/handler/stream gates drifted")

    def test_moved_mcp_event_files_fail_closed(self) -> None:
        for relative in (MCP_CONNECTION, MCP_CLIENT):
            with self.subTest(relative=relative):
                (self.root / MODULE).write_text(REAL_MODULE, encoding="utf-8")
                write_flag_files(self.root)
                (self.root / relative).unlink()
                self.assert_fails("MCP event code exists", relative)

    def test_older_pin_registry_diagnosis_is_hedged(self) -> None:
        # A registry without console_watches could be an older pin (the flag
        # never existed) or a shipped feature; the diagnosis must not claim
        # "always on".
        self.edit(
            FLAG_REGISTRY,
            '  console_watches:\n'
            '    "Watch Slack threads, GitHub pull requests, issues, commits and Actions runs, and '
            "the workspace's MCP servers' events through OpenCode Console, and wake sessions when they change.\",\n",
            "",
        )
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("differs from the reviewed v2.7.0 text", result.stderr)
        self.assertIn("may predate the flag", result.stderr)
        self.assertNotIn("always on", result.stderr)


class UnflaggedControlTests(unittest.TestCase):
    """WI#1312: v2.7.0 removed the mcp_skills, identities and litellm flags, so
    the wrapper's negatives became silent no-ops. Every decision point is
    compiled out, and every drift in its reviewed text fails closed."""

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name) / "opencode"
        self.root.mkdir()
        write_tree(self.root, with_tunnel=True)
        write_flag_files(self.root)
        write_control_files(self.root)

    def read(self, relative: str) -> str:
        return (self.root / relative).read_text(encoding="utf-8")

    def assert_fails(self, *fragments: str) -> None:
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 1, result.stdout)
        for fragment in fragments:
            self.assertIn(fragment, result.stderr)
        # The controls run before the tunnel is stubbed, so a failed build
        # never leaves a half-prepared tree behind.
        self.assertNotIn(STUB_MARK, (self.root / MODULE).read_text(encoding="utf-8"))

    def rebuild(self) -> None:
        """A fresh reviewed tree, so each drift case starts from the pin."""
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name) / "opencode"
        self.root.mkdir()
        write_tree(self.root, with_tunnel=True)
        write_flag_files(self.root)
        write_control_files(self.root)

    def test_controls_are_compiled_out(self) -> None:
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("compiled out the unflagged v2.7.0 MCP skills", result.stdout)

        mcp = self.read(MCP_INDEX)
        self.assertNotIn("skills: true", mcp)
        self.assertEqual(mcp.count("skills: false,"), 2)
        self.assertIn("const identityOf = (_config: Mcp.ServerConfig | undefined) => undefined", mcp)
        self.assertIn("return { tools: saved.tools, instructions: saved.instructions, skills: [] }", mcp)
        self.assertNotIn("McpClient.decodeSkills(saved.skills)", mcp)

        identity = self.read(IDENTITY)
        self.assertIn("export const configured = (_entries: readonly Entry[])", identity)
        self.assertIn("export const referenced = (_headers: Readonly<Record<string, string>> | undefined)", identity)
        self.assertNotIn("entry.info.identities", identity)

        provider = self.read(CONFIG_PROVIDER_PLUGIN)
        self.assertIn("if (false && provider.identity && !integrations.get(integrationID)) continue", provider)
        self.assertIn("const named = false ? item.identity : undefined", provider)
        self.assertIn("identity: undefined as string | undefined,", self.read(FOLD_PROVIDER))

        for relative, plugin_id in ((IDENTITY_PLUGIN, "opencode.config.identity"),
                                     (LITELLM_PLUGIN, "opencode.provider.litellm")):
            stub = self.read(relative)
            self.assertIn(f'id: "{plugin_id}"', stub)
            self.assertIn("effect: Effect.fn(function* (_ctx) {})", stub)
            self.assertNotIn("editor.identity(", stub)
        self.assertNotIn("/.well-known/litellm-cli-auth", self.read(LITELLM_PLUGIN))
        self.assertIn(STUB_MARK, self.read(MODULE))

    def test_pin_without_the_control_surface_passes(self) -> None:
        for relative in (MCP_INDEX, IDENTITY, IDENTITY_PLUGIN, CONFIG_PROVIDER_PLUGIN,
                         FOLD_PROVIDER, LITELLM_PLUGIN):
            (self.root / relative).unlink()
        result = run_guard(self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("no unflagged v2.7.0 control surface", result.stdout)

    def test_moved_control_file_fails_closed(self) -> None:
        for relative in (MCP_INDEX, IDENTITY, IDENTITY_PLUGIN, CONFIG_PROVIDER_PLUGIN,
                         FOLD_PROVIDER, LITELLM_PLUGIN):
            with self.subTest(relative=relative):
                self.rebuild()
                (self.root / relative).unlink()
                self.assert_fails("is gone", relative)

    def test_reshaped_decision_point_fails_closed(self) -> None:
        for relative, old, new in (
            (MCP_INDEX,
             "                clientInfo: options?.clientInfo,\n                skills: true,\n",
             "                clientInfo: options?.clientInfo,\n                skills: spec.skills,\n"),
            (MCP_INDEX,
             "          clientInfo: options?.clientInfo,\n          skills: true,\n",
             "          clientInfo: options?.clientInfo,\n          skills: input.skills,\n"),
            (MCP_INDEX, "        config?.type === \"remote\" && config.identity ? config.identity : undefined\n",
             "        config?.identity\n"),
            (IDENTITY, "  Object.assign({}, ...entries.flatMap((entry) => (entry.type === \"document\" ? [entry.info.identities ?? {}] : [])))\n",
             "  Object.assign({}, ...entries.map((entry) => entry.info.identities ?? {}))\n"),
            (IDENTITY, "  new Set(Object.values(headers ?? {}).flatMap((value) => Array.from(value.matchAll(PLACEHOLDER), (m) => m[1])))\n",
             "  new Set(Object.keys(headers ?? {}))\n"),
            (CONFIG_PROVIDER_PLUGIN, "        if (provider.identity && !integrations.get(integrationID)) continue\n",
             "        if (provider.identity) continue\n"),
            (CONFIG_PROVIDER_PLUGIN, "        const named = item.identity\n",
             "        const named = item.identity ?? undefined\n"),
            (FOLD_PROVIDER, "    identity: items.findLast((item) => item.identity)?.identity,\n",
             "    identity: items.at(-1)?.identity,\n"),
        ):
            with self.subTest(relative=relative, old=old[:40]):
                self.rebuild()
                path = self.root / relative
                text = path.read_text(encoding="utf-8")
                self.assertEqual(text.count(old), 1, old)
                path.write_text(text.replace(old, new), encoding="utf-8")
                self.assert_fails("no longer holds the sole reviewed v2.7.0 text")

    def test_second_site_for_a_control_fails_closed(self) -> None:
        # A second site upstream adds later must fail the build, not ship open.
        for relative, marker in (
            ("packages/core/src/mcp/second.ts", "const spec = { skills: true, }\n"),
            ("packages/core/src/config/plugin/second-identity.ts", "editor.identity(integrationID)\n"),
            ("packages/core/src/plugin/provider/second-litellm.ts",
             "const url = `${root}/.well-known/litellm-cli-auth`\n"),
        ):
            with self.subTest(marker=marker):
                self.rebuild()
                other = self.root / relative
                other.parent.mkdir(parents=True, exist_ok=True)
                other.write_text(marker, encoding="utf-8")
                self.assert_fails("the WI#1312 compile-out left", relative)

    def test_reshaped_plugin_head_fails_closed(self) -> None:
        for relative, old, new in (
            (IDENTITY_PLUGIN, 'import { ConfigEntryObserver } from "./entry-observer.js"\n', ""),
            (LITELLM_PLUGIN, "    const config = yield* Effect.serviceOption(Config.Service)\n", ""),
        ):
            with self.subTest(relative=relative):
                self.rebuild()
                path = self.root / relative
                text = path.read_text(encoding="utf-8")
                self.assertEqual(text.count(old), 1, old)
                path.write_text(text.replace(old, new), encoding="utf-8")
                self.assert_fails("no longer holds the sole reviewed v2.7.0 head text", relative)

    def test_extra_plugin_export_fails_closed(self) -> None:
        # A whole-file stub must never drop an export other modules import.
        self.rebuild()
        (self.root / LITELLM_PLUGIN).write_text(
            self.read(LITELLM_PLUGIN) + "export const LiteLLMContract = 1\n", encoding="utf-8"
        )
        self.assert_fails("no longer exports exactly", "LiteLLMContract")


def load_python_module(name: str, path: pathlib.Path):
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise AssertionError(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class RegistryParityTests(unittest.TestCase):
    def test_compile_out_and_exposure_assert_share_the_reviewed_registry(self) -> None:
        compile_out = load_python_module("compile_out_remote_tunnel_registry", SCRIPT)
        exposure = load_python_module(
            "exposure_policy_assert_registry", SCRIPT.parent / "exposure_policy_assert.py",
        )
        self.assertEqual(compile_out.REVIEWED_FLAGS, exposure.REVIEWED_FLAGS)
        self.assertEqual(len(compile_out.REVIEWED_FLAGS), 22)
        self.assertNotIn("env_secrets", compile_out.REVIEWED_FLAGS)
        self.assertNotIn("mcp_skills", compile_out.REVIEWED_FLAGS)
        self.assertNotIn("identities", compile_out.REVIEWED_FLAGS)
        self.assertNotIn("litellm", compile_out.REVIEWED_FLAGS)
        self.assertNotIn("opencode_api", compile_out.REVIEWED_FLAGS)
        self.assertNotIn("compaction_jobs", compile_out.REVIEWED_FLAGS)
        for added in ("bifrost", "portkey", "session_asset", "side_threads",
                      "sidebar_multi_select", "tool_updates"):
            self.assertIn(added, compile_out.REVIEWED_FLAGS)

    def test_parsed_registry_equality_is_enforced(self) -> None:
        compile_out = load_python_module("compile_out_remote_tunnel_equality", SCRIPT)
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary) / "opencode"
            root.mkdir()
            write_tree(root, with_tunnel=True)
            write_flag_files(root)
            reviewed = compile_out.REVIEWED_FLAGS
            stderr = io.StringIO()
            try:
                # This deliberate rebind is the negative fixture for the
                # equality check. Capture the checker's FATAL instead of
                # letting it reach the build-test log, where the bare line
                # looked like registry drift in master pipeline 9297; every
                # other drift fixture runs the guard as a captured subprocess
                # (WI#1042).
                compile_out.REVIEWED_FLAGS = tuple(flag for flag in reviewed if flag != "todo")
                with contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as caught:
                    compile_out.check_flag_pin_anchor(root, compile_out.scan_sources(root))
                self.assertEqual(caught.exception.code, 1)
            finally:
                compile_out.REVIEWED_FLAGS = reviewed
            self.assertIn("differs from REVIEWED_FLAGS", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
