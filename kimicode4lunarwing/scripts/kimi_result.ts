/**
 * kimi_result.ts — Helpers for extracting assistant text and error messages
 * from Kimi Code CLI stream-json output.
 */

import { truncateUtf8Tail, utf8ByteLength } from "./lunarwing_runtime.js"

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

// Bound each field independently so a task-owned setting cannot crowd out the CLI error.
const FAILURE_STDERR_BYTES = 2_048
const MODEL_ALIAS_BYTES = 256
const ENDPOINT_BYTES = 1_024

/**
 * WI#1279: a failed prompt turn may leave only a generic error and a path to
 * a container-local log on stderr. The configured alias and endpoint help
 * operators check for configuration drift. They cannot establish whether a
 * request reached the provider or why the turn failed.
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
  parts.push(`configured model alias=${modelAlias(model) ?? "unknown"}`)
  const endpoint = sanitizedEndpoint(baseUrl)
  if (endpoint) parts.push(`configured endpoint=${endpoint}`)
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

function modelAlias(model: string | undefined): string | undefined {
  const alias = model?.trim()
  return alias && utf8ByteLength(alias) <= MODEL_ALIAS_BYTES ? alias : undefined
}

function sanitizedEndpoint(baseUrl: string | undefined): string | undefined {
  const value = baseUrl?.trim()
  if (!value) return undefined
  try {
    const url = new URL(value)
    if (url.protocol !== "http:" && url.protocol !== "https:") return undefined
    const endpoint = url.origin + url.pathname
    return utf8ByteLength(endpoint) <= ENDPOINT_BYTES ? endpoint : undefined
  } catch {
    // Guessing a host from unparsed text can include userinfo, query or fragment.
    return undefined
  }
}

/**
 * Extract a per-task snapshot from the config checked by ensureGuardHook.
 * The model's base_url takes precedence over its provider's. The snapshot
 * omits the api_key setting, URL userinfo, query and fragment. Missing
 * diagnostic fields do not prevent a launch.
 */
export function kimiModelCoordinates(config: string | undefined): { model?: string; baseUrl?: string } {
  if (!config) return {}
  const tables = parseTomlTables(config)
  const model = modelAlias(stringValue(tables.get(""), "default_model"))
  if (!model) return {}
  const modelTable = tables.get(`models."${model}"`)
  const provider = stringValue(modelTable, "provider")
  const modelBaseUrl = stringValue(modelTable, "base_url")
  const providerBaseUrl = provider ? stringValue(tables.get(`providers.${provider}`), "base_url") : undefined
  const baseUrl = sanitizedEndpoint(modelBaseUrl ?? providerBaseUrl)
  return baseUrl ? { model, baseUrl } : { model }
}

/**
 * The TOML subset the lane's config uses: `[table]` / `[[array]]` headers and
 * single-line string settings. Collect only the three keys used for diagnostics.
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
    const setting = /^(default_model|provider|base_url)\s*=\s*(.+)$/.exec(line)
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
