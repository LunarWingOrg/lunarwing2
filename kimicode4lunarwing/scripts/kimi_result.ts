/**
 * kimi_result.ts — Helpers for extracting assistant text and error messages
 * from Kimi Code CLI stream-json output.
 */

import { readFileSync } from "node:fs"
import { join } from "node:path"

import { truncateUtf8Tail } from "./lunarwing_runtime.js"

export function extractAssistantText(messages: readonly KimiMessage[]): string {
  if (!Array.isArray(messages)) return ""
  // The canonical result is the LAST assistant message with non-empty
  // content — intermediate thinking/tool-call messages are progress, not
  // the answer (matches collectOutput in the task executor).
  for (let i = messages.length - 1; i >= 0; i--) {
    const msg = messages[i]
    if (!msg || msg.role !== "assistant") continue
    const content = typeof msg.content === "string" ? msg.content.trim() : ""
    if (content.length > 0) return content
  }
  return ""
}

export function kimiErrorMessage(error: unknown): string {
  if (error === undefined || error === null) return "Unknown kimi error"
  if (error instanceof Error) return error.message || "Unknown kimi error"
  if (typeof error === "string") return error
  if (typeof error === "object") {
    const e = error as Record<string, unknown>
    const message = e.message
    if (typeof message === "string" && message.length > 0) return message
    const stderr = e.stderr
    if (typeof stderr === "string" && stderr.length > 0) return stderr
  }
  return "Unknown kimi error"
}

/** How much of the CLI's own stderr the failure text carries (WI#1279). */
const FAILURE_STDERR_BYTES = 2_048

/**
 * WI#1279: what a failed prompt turn tells the operator when the executor
 * reports it. The CLI can exit non-zero after a failed model turn with only a
 * generic line (`failed to run prompt: Prompt turn ended with reason: failed`)
 * plus a log path on its stderr, while the reason itself stays in the CLI's
 * own log file — unreachable from the daemon and from the tenant sandbox. So
 * the task error carries the exit code, the CLI's own stderr tail and the
 * effective model/provider coordinates, and never the log path (a container
 * path an operator cannot open).
 *
 * The provider coordinate is the config's `base_url` host and path only, with
 * any userinfo (`user:password@`) removed: it answers "did the model endpoint
 * drift?" without copying a credential into a task result that leaves the
 * worker. The API key is never read.
 */
export function composeKimiFailure(
  exitCode: number | null,
  stderr: string,
  model: string | undefined,
  baseUrl: string | undefined,
): string {
  const parts = [`kimi exited with code ${exitCode ?? "unknown"}`]
  const tail = lastNonEmptyLine(truncateUtf8Tail(stripLogPathLines(stderr), FAILURE_STDERR_BYTES))
  if (tail) parts.push(`CLI: ${tail}`)
  parts.push(`model=${model?.trim() || "unknown"}`)
  const endpoint = sanitizedEndpoint(baseUrl)
  if (endpoint) parts.push(`endpoint=${endpoint}`)
  return parts.join("; ")
}

function lastNonEmptyLine(text: string): string {
  const lines = text.split(/\r?\n/)
  for (let i = lines.length - 1; i >= 0; i--) {
    const line = lines[i]?.trim() ?? ""
    if (line.length > 0) return line
  }
  return ""
}

const LOG_PATH_LINE = /(^|\s)(?:~\/|\/|\.{1,2}\/)[^\s]*\blog\b[^\s]*/

/**
 * The CLI points at its own log file instead of naming the reason, and that
 * file lives inside the worker container where neither the daemon nor the
 * tenant sandbox can read it. Keep such a line out of the task error and keep
 * the line above it, which is the CLI's own description of the failure.
 */
export function stripLogPathLines(stderr: string): string {
  return stderr
    .split(/\r?\n/)
    .filter((line) => !LOG_PATH_LINE.test(line))
    .join("\n")
    .trim()
}

function sanitizedEndpoint(baseUrl: string | undefined): string {
  const value = baseUrl?.trim()
  if (!value) return ""
  try {
    const url = new URL(value)
    // Only an http(s) endpoint is reported in full. Anything else — including
    // a value whose leading `word:` the parser reads as its own scheme, so
    // `user:secret@host/v1` parses with the credential as a path — is
    // reported by host alone.
    if (url.protocol !== "http:" && url.protocol !== "https:") {
      return `unparseable base_url (host=${hostOf(value)})`
    }
    url.username = ""
    url.password = ""
    url.search = ""
    url.hash = ""
    return url.toString()
  } catch {
    // A value the parser rejects may carry anything; report only its host.
    return `unparseable base_url (host=${hostOf(value)})`
  }
}

function hostOf(value: string): string {
  const withoutScheme = value.replace(/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//, "")
  const authority = withoutScheme.split("/")[0] ?? ""
  return authority.slice(authority.lastIndexOf("@") + 1)
}

/**
 * The model and endpoint the CLI would actually call, read from the config
 * file the task runs against. WI#1279: a prompt turn that fails 3/3 while the
 * worker reports ready is either the model/API turn or a drifted provider
 * wiring, and the config file is the only place that says which endpoint the
 * lane is pointed at — so it is read here, for the error text only.
 *
 * It is read from `KIMI_CODE_HOME`, the directory the executor hands the child,
 * never from the task's own environment. When a `providers` table names the
 * model's provider, that provider's `base_url` is reported; the model's own
 * `base_url`, when it has one, wins. The api_key is never read. A file that is
 * missing, unreadable or shaped differently yields no coordinates rather than
 * failing the task: the coordinates are diagnostics, not a gate.
 */
export function kimiModelCoordinates(home: string | undefined): { model?: string; baseUrl?: string } {
  if (!home) return {}
  let text: string
  try {
    text = readFileSync(join(home, "config.toml"), "utf8")
  } catch {
    return {}
  }
  const tables = parseTomlTables(text)
  const model = stringValue(tables.get(""), "default_model")
  if (!model) return {}
  const modelTable = tables.get(`models."${model}"`)
  const provider = stringValue(modelTable, "provider")
  const modelBaseUrl = stringValue(modelTable, "base_url")
  const providerBaseUrl = provider ? stringValue(tables.get(`providers.${provider}`), "base_url") : undefined
  const baseUrl = modelBaseUrl ?? providerBaseUrl
  return baseUrl ? { model, baseUrl } : { model }
}

/**
 * The TOML subset the lane's config uses: `[table]` / `[[array]]` headers and
 * `key = "string"` lines, with `#` comments and blank lines ignored. A line
 * the subset does not cover (an inline table, a multi-line array) is skipped
 * rather than guessed at, so a coordinate is either read correctly or absent.
 */
function parseTomlTables(text: string): Map<string, Map<string, string>> {
  const tables = new Map<string, Map<string, string>>()
  let current = tableOf(tables, "")
  for (const raw of text.split(/\r?\n/)) {
    const line = stripComment(raw).trim()
    if (line.length === 0) continue
    const header = /^\[\[?([^\]]+)\]\]?$/.exec(line)
    if (header?.[1]) {
      current = tableOf(tables, header[1].trim())
      continue
    }
    const setting = /^([A-Za-z0-9_.-]+)\s*=\s*(.+)$/.exec(line)
    const value = setting?.[2] ? stringLiteral(setting[2].trim()) : undefined
    if (setting?.[1] && value !== undefined) current.set(setting[1], value)
  }
  return tables
}

function tableOf(tables: Map<string, Map<string, string>>, name: string): Map<string, string> {
  const existing = tables.get(name)
  if (existing) return existing
  const created = new Map<string, string>()
  tables.set(name, created)
  return created
}

function stripComment(line: string): string {
  let inString = false
  for (let i = 0; i < line.length; i++) {
    const char = line[i]
    if (char === '"' && line[i - 1] !== "\\") inString = !inString
    if (char === "#" && !inString) return line.slice(0, i)
  }
  return line
}

function stringLiteral(value: string): string | undefined {
  const quoted = /^"((?:[^"\\]|\\.)*)"$/.exec(value)
  if (!quoted?.[1]) return undefined
  return quoted[1].replace(/\\(["\\])/g, "$1")
}

function stringValue(table: Map<string, string> | undefined, key: string): string | undefined {
  const value = table?.get(key)
  return value && value.trim().length > 0 ? value : undefined
}

export interface KimiMessage {
  role: string
  content?: string
  tool_calls?: Array<{
    id: string
    type: string
    function: { name: string; arguments: string }
  }>
  tool_call_id?: string
}
