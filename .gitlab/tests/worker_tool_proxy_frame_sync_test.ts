/**
 * worker_tool_proxy_frame_sync_test.ts — WI#1212 regression harness.
 *
 * The OpenCode v1/v2 tool-proxy suites used to wait a fixed 100 ms after
 * `ipcRequest` before asserting on the fake hub's frames, while the client
 * writes in the asynchronous `connect` callback. A valid request that misses
 * that window fails the suite on a zero-frame assertion, and a failed
 * assertion stops a protected worker image build (OpenCode 2 candidate
 * 265011 at `lunarwing_tool_proxy_test.ts:134`).
 *
 * This harness drives the real suites against real Unix sockets, one case per
 * process. It delays or suppresses the selected client's write or records
 * the resulting frame twice at the fake hub:
 *
 *   - a delayed valid request passes (the suite waits for the frame),
 *   - a missing frame fails with the bounded diagnostic instead of hanging,
 *   - a duplicate frame still fails the exact-count assertion, so the wait
 *     must not have weakened any check.
 *
 * Candidate 265011 failed on task-2's list request. In a separate
 * reproduction, delaying task B's write lost its `still live` result
 * in v2's two-task close case. Run from a worker lane: `bun <this file>`.
 */

import assert from "node:assert/strict"
import { spawnSync } from "node:child_process"
import { mkdtempSync, readFileSync, rmSync, cpSync, writeFileSync } from "node:fs"
import { join } from "node:path"

const REPO_ROOT = join(import.meta.dir, "..", "..")
const SUITE = "lunarwing_tool_proxy_test.ts"
const DELAY_MS = 180
const RUN_TIMEOUT_MS = 120_000
const MISSING_DIAGNOSTIC = "timed out after 5000 ms waiting for"

// The suite's single asynchronous client write, and the fake hub's only
// record of a frame. Rewrite one per case and fail if the match is ambiguous.
const CONNECT_WRITE = 'conn.on("connect", () => conn.write(JSON.stringify(request) + "\\n"))'
const HUB_PUSH = "this.sent.push(data)"

interface LaneCase {
  readonly name: string
  /** Marker inside the serialized IPC request line. */
  readonly request: string
  /** Marker inside the hub frame the relay emits for it. */
  readonly frame: string
}

const LANES: ReadonlyArray<{
  readonly lane: string
  readonly dir: string
  readonly cases: ReadonlyArray<LaneCase>
}> = [
  {
    lane: "opencode2",
    dir: join(REPO_ROOT, "opencode2.4lunarwing", "scripts"),
    cases: [
      { name: "task-1 call", request: "call-abc", frame: "call-abc" },
      { name: "task-2 list", request: "list", frame: "tool_list" },
      { name: "task-4 scoped", request: "call-scoped", frame: "call-scoped" },
      { name: "task-5 pending", request: "call-pending", frame: "call-pending" },
      { name: "task-close-b survives", request: "call-b-survives", frame: "call-b-survives" },
      { name: "task-drop", request: "call-drop", frame: "call-drop" },
    ],
  },
  {
    lane: "opencode",
    dir: join(REPO_ROOT, "opencode4lunarwing", "scripts"),
    cases: [
      { name: "task-1 call", request: "call-abc", frame: "call-abc" },
      { name: "task-2 list", request: "list", frame: "tool_list" },
      { name: "task-4 scoped", request: "call-scoped", frame: "call-scoped" },
      { name: "task-5 pending", request: "call-pending", frame: "call-pending" },
      { name: "task-drop", request: "call-drop", frame: "call-drop" },
    ],
  },
]

type Mode = "delay" | "suppress" | "duplicate"

function rewriteOnce(source: string, needle: string, replacement: string): string {
  const parts = source.split(needle)
  assert.equal(parts.length - 1, 1, `expected exactly one ${JSON.stringify(needle)} in ${SUITE}`)
  return parts.join(replacement)
}

function inject(source: string, mode: Mode, testCase: LaneCase): string {
  if (mode === "duplicate") {
    const frame = JSON.stringify(testCase.frame)
    return rewriteOnce(source, HUB_PUSH, `${HUB_PUSH}\n    if (data.includes(${frame})) ${HUB_PUSH}`)
  }
  const request = JSON.stringify(testCase.request)
  const write =
    'conn.on("connect", () => {\n' +
    '      const line = JSON.stringify(request) + "\\n"\n' +
    `      if (!line.includes(${request})) { conn.write(line); return }\n` +
    (mode === "delay" ? `      setTimeout(() => conn.write(line), ${DELAY_MS})\n` : "") +
    "    })"
  return rewriteOnce(source, CONNECT_WRITE, write)
}

function runSuite(laneDir: string, source: string) {
  // Failed children leave their sockets behind. Keep them under our cleanup
  // guard and the prefix short: the nested close-sabotage path takes 101 bytes.
  const scratch = mkdtempSync("/tmp/tp-")
  try {
    const scripts = join(scratch, "scripts")
    cpSync(laneDir, scripts, { recursive: true })
    writeFileSync(join(scripts, SUITE), source, "utf8")
    const { status, signal, error, stdout, stderr } = spawnSync(process.execPath, [SUITE], {
      cwd: scripts,
      env: { ...process.env, TMPDIR: scratch, FORCE_COLOR: "0" },
      encoding: "utf8",
      timeout: RUN_TIMEOUT_MS,
    })
    if (error) throw error
    assert.equal(signal, null, `${SUITE} terminated by ${signal}\n${stderr}`)
    return { status, stderr, output: `exit ${status}\n${stdout}${stderr}` }
  } finally {
    rmSync(scratch, { recursive: true, force: true })
  }
}

let failures = 0

function check(label: string, condition: boolean, detail: string): void {
  if (condition) {
    console.log(`ok   ${label}`)
    return
  }
  failures += 1
  console.error(`FAIL ${label}\n${detail}`)
}

for (const { lane, dir, cases } of LANES) {
  const source = readFileSync(join(dir, SUITE), "utf8")

  const baseline = runSuite(dir, source)
  check(`${lane}: unmodified suite passes`, baseline.status === 0, baseline.output)

  for (const testCase of cases) {
    const delayed = runSuite(dir, inject(source, "delay", testCase))
    check(`${lane}: ${testCase.name} — a delayed valid request passes`, delayed.status === 0, delayed.output)

    const suppressed = runSuite(dir, inject(source, "suppress", testCase))
    check(
      `${lane}: ${testCase.name} — a missing frame fails with the bounded diagnostic`,
      suppressed.status === 1 && suppressed.stderr.includes(MISSING_DIAGNOSTIC),
      suppressed.output,
    )

    const duplicated = runSuite(dir, inject(source, "duplicate", testCase))
    check(
      `${lane}: ${testCase.name} — a duplicate frame still fails the exact count`,
      duplicated.status === 1 &&
        duplicated.stderr.includes(`AssertionError: ${testCase.name}: expected exactly one hub frame`) &&
        /^2 !== 1$/m.test(duplicated.stderr),
      duplicated.output,
    )
  }
}

if (failures > 0) {
  console.error(`\n${failures} tool-proxy frame-sync check(s) failed`)
  process.exit(1)
}
console.log("worker tool-proxy frame-sync self-check passed")
