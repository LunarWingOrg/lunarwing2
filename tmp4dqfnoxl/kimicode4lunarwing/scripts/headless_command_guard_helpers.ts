import assert from "node:assert/strict"
import { spawnSync } from "node:child_process"
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { fileURLToPath } from "node:url"
import { join } from "node:path"

/**
 * Shared fixture for the headless command guard suites.
 *
 * WI#977: the regression coverage lives in five `headless_command_guard_*_test.ts`
 * suites so node --test can run the slices side by side. Before the split one
 * file carried all 144 cases and took about 257 s at four loaded cores, 86% of
 * the half-limit target the work item sets for slow hardware.
 */

const guardPath = fileURLToPath(new URL("../hooks/headless_command_guard.mjs", import.meta.url))

type ListenerWord = { text: string; quoted: boolean }

async function guardSyntax() {
  // Test the real readers without changing how the deployed hook starts.
  // Only the checked-in JS is loaded; fixture shell strings are never executed.
  const source = readFileSync(guardPath, "utf8").trimEnd()
  const cli = 'main().catch(() => deny("guard failed unexpectedly"));'
  assert.ok(source.endsWith(cli))
  const library = source.slice(0, -cli.length) +
    "export { commandSegments, clauseText, quoteScan, listenerSegments, listenerWordList, shellWordLevelView, oneLinerCode };"
  return await import("data:text/javascript;base64," + Buffer.from(library).toString("base64")) as {
    commandSegments: (text: string) => string[]
    clauseText: (text: string, from: number) => string
    quoteScan: (text: string) => { substitutions: Map<number, number> }
    listenerSegments: (text: string) => Iterable<ListenerWord[]>
    listenerWordList: (words: ListenerWord[]) => string[]
    shellWordLevelView: (text: string) => string
    oneLinerCode: (rest: string, name: string) => string | null
  }
}

function runGuard(payload: unknown) {
  const input = typeof payload === "string" ? payload : JSON.stringify(payload)
  const result = spawnSync(process.execPath, [guardPath], {
    input,
    encoding: "utf8",
    timeout: 10_000,
  })
  return result
}

function assertBlocked(command: string, reasonFragment?: string) {
  const result = runGuard({
    hook_event_name: "PreToolUse",
    session_id: "session_test",
    tool_name: "Bash",
    tool_input: { command },
  })
  assert.equal(result.status, 2, `expected block for: ${command}\nstderr: ${result.stderr}`)
  assert.match(result.stderr, /headless-guard: denied/, `block reason on stderr for: ${command}`)
  if (reasonFragment) {
    assert.match(result.stderr, new RegExp(reasonFragment), `reason mentions ${reasonFragment}`)
  }
}

function assertAllowed(command: string) {
  const result = runGuard({
    hook_event_name: "PreToolUse",
    session_id: "session_test",
    tool_name: "Bash",
    tool_input: { command },
  })
  assert.equal(result.status, 0, `expected allow for: ${command}\nstderr: ${result.stderr}`)
}

const RM_SAFE_TEMP_ROOTS = ["/tmp", "/temp", "/var/tmp"]

function isUnderSafeTempRoot(path: string) {
  return RM_SAFE_TEMP_ROOTS.some((root) => path === root || path.startsWith(`${root}/`))
}

/** The redirection spellings bash accepts (`man bash`, REDIRECTION). */
const REDIRECT_FORMS = [
  "2>&1", ">&2", "<&0", "2>& 1", "<&0-", "2>&1-", "{fd}>&1",
  "&>/tmp/o", "&>>/tmp/o", ">&/tmp/o",
  ">|/tmp/o",
  "</dev/null", "0</dev/null", ">/tmp/o", "1>/tmp/o", ">>/tmp/o",
  "<<<x", "<>/tmp/o", "{fd}>/tmp/o", "2> /dev/null", "> /tmp/o",
]

export {
  assert,
  guardPath,
  guardSyntax,
  runGuard,
  assertBlocked,
  assertAllowed,
  RM_SAFE_TEMP_ROOTS,
  isUnderSafeTempRoot,
  REDIRECT_FORMS,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
  tmpdir,
  spawnSync,
  join,
  fileURLToPath,
  type ListenerWord,
}
