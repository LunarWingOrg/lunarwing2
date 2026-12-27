/**
 * kimi_result.ts — Helpers for extracting assistant text and error messages
 * from Kimi Code CLI stream-json output.
 */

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
  const tail = lastNonEmptyLine(stripLogPathLines(stderr))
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
