import assert from "node:assert/strict"
import { execFileSync, spawn, type ChildProcess } from "node:child_process"
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"

import { expandWorkspacePath, isNonRetryableBootstrapErrno, resolveWorkspacePath, resolveTaskWorkspace, workspacePathsOverlap } from "./workspace_path"

const workspaceRoot = "/workspace"

// WI#1194: a bare `child.kill("SIGKILL")` only queues the signal — the child
// stays runnable until the kernel reaps it and can still mkdir/symlink inside
// the temp root while the parent's `rmSync` walks it (ENOTEMPTY, job 259881).
// The teardown helpers below await the real `exit` event before removing
// anything, and never let a cleanup failure mask the script's own assertion.
const EXIT_WAIT_MS = 30_000
const KILL_GRACE_MS = 3_000

/** Await `exited`, or resolve after `ms` so teardown can never hang the file. */
function withTimeout(exited: Promise<void>, ms: number): Promise<void> {
  return new Promise<void>((resolve) => {
    const timer = setTimeout(() => resolve(), ms)
    timer.unref()
    void exited.then(() => { clearTimeout(timer); resolve() })
  })
}

/**
 * Kill `child` and wait until it has actually exited.
 *
 * The `exit` listener is registered BEFORE the signal is sent, so a child that
 * never started (a failed spawn raises `error`, and an already-dead pid still
 * emits `exit`) resolves instead of hanging. SIGTERM goes first so a child
 * that wants to finish cleanly can, and the grace timer escalates to SIGKILL
 * for one that ignores it; the timeout bounds the wait itself.
 */
async function killAndWait(child: ChildProcess): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) return
  const exited = new Promise<void>((resolve) => {
    child.once("exit", () => resolve())
    child.once("error", () => resolve())
  })
  child.kill("SIGTERM")
  const escalate = setTimeout(() => child.kill("SIGKILL"), KILL_GRACE_MS)
  escalate.unref()
  try {
    await withTimeout(exited, EXIT_WAIT_MS)
  } finally {
    clearTimeout(escalate)
  }
}

/**
 * Stop a swap attacker, then remove its directories.
 *
 * Swallowing the removal error is deliberate: this runs from a `finally`, and
 * a throw there replaces the assertion failure that made the script fail —
 * which is how a real containment escape could surface as a teardown ENOTEMPTY
 * with no assertion in the trace. When the body passed, a cleanup failure must
 * still fail the run, so `cleanupError` is reported after the `finally` rather
 * than thrown from inside it.
 */
async function stopAttackerAndClean(
  child: ChildProcess,
  directories: string[],
  cleanupError: { error: unknown },
): Promise<void> {
  try {
    await killAndWait(child)
  } finally {
    for (const directory of directories) {
      try {
        rmSync(directory, { recursive: true, force: true })
      } catch (error) {
        if (cleanupError.error === undefined) cleanupError.error = error
        console.error(`teardown could not remove ${directory}: ${String(error)}`)
      }
    }
  }
}

assert.equal(expandWorkspacePath("~/a/b", workspaceRoot), "/workspace/a/b")
assert.equal(expandWorkspacePath("~", workspaceRoot), "/workspace")
assert.equal(expandWorkspacePath("/abs", workspaceRoot), "/abs")
assert.equal(expandWorkspacePath("rel", workspaceRoot), "/workspace/rel")
assert.equal(expandWorkspacePath("~opencode/foo", workspaceRoot), "~opencode/foo")

// resolveWorkspacePath canonicalizes and confines against real filesystem paths.
const root = mkdtempSync(join(tmpdir(), "oc2-ws-"))
try {
  const project = join(root, "project")
  mkdirSync(project, { recursive: true })
  const alias = join(root, "alias")
  symlinkSync(project, alias)

  assert.equal(resolveWorkspacePath("project", root), project)
  assert.equal(resolveWorkspacePath("alias", root), project)
  assert.equal(resolveWorkspacePath("~", root), root)
  assert.throws(() => resolveWorkspacePath("..", root), /escapes WORKSPACE_ROOT/)
  const escape = join(root, "escape")
  symlinkSync(tmpdir(), escape)
  assert.throws(() => resolveWorkspacePath("escape", root), /escapes WORKSPACE_ROOT/)
  const cron = { project_dir: "missions/default", cron_tick: { event: "cron.tick" } }
  assert.throws(() => resolveTaskWorkspace({ project_dir: cron.project_dir }, root), /ENOENT/)
  assert.equal(resolveTaskWorkspace(cron, root), join(root, cron.project_dir))
  assert.equal(resolveTaskWorkspace(cron, root), join(root, cron.project_dir))
  for (const project_dir of ["../bad", "/tmp/bad", "~", "missions/../bad", "escape/cron-escape", "alias/new"]) {
    assert.throws(() => resolveTaskWorkspace({ ...cron, project_dir }, root), /Invalid workspace path/)
  }
  assert.equal(existsSync(join(project, "new")), false)
  // DS-3: assert the actual escape target was not created, not just a decoy.
  assert.equal(existsSync(join(tmpdir(), "cron-escape")), false)
  // DS-2/DS-7: a non-directory component is a permanent failure naming the component.
  const fileRoot = mkdtempSync(join(tmpdir(), "oc2-cron-file-"))
  try {
    writeFileSync(join(fileRoot, "missions"), "not a directory")
    assert.throws(
      () => resolveTaskWorkspace({ project_dir: "missions/x", cron_tick: { event: "cron.tick" } }, fileRoot),
      /Invalid workspace path for cron tick:.*component 'missions'.*ENOTDIR/,
    )
    // DS-3: a FIFO component fails fast with ENOTDIR via O_DIRECTORY; without
    // it the blocking FIFO open would hang (outer timeout is the only tell).
    execFileSync("mkfifo", [join(fileRoot, "fifo")])
    assert.throws(
      () => resolveTaskWorkspace({ project_dir: "fifo/x", cron_tick: { event: "cron.tick" } }, fileRoot),
      /Invalid workspace path for cron tick:.*component 'fifo'.*ENOTDIR/,
    )
  } finally {
    rmSync(fileRoot, { recursive: true, force: true })
  }
} finally {
  rmSync(root, { recursive: true, force: true })
}

assert.equal(workspacePathsOverlap("/workspace/project", "/workspace/project"), true)
assert.equal(workspacePathsOverlap("/workspace/project", "/workspace/project/src"), true)
assert.equal(workspacePathsOverlap("/workspace/project/src", "/workspace/project"), true)
assert.equal(workspacePathsOverlap("/workspace/project-a", "/workspace/project-b"), false)

// WI#375 DS-5: in-root names starting with ".." are not path escapes —
// `relative()` yields "..foo" for such a child, and a startsWith("..")
// predicate misclassifies it as an escape.
{
  const ds5Root = mkdtempSync(join(tmpdir(), "opencode2-workspace-"))
  const dotdotPrefixed = join(ds5Root, "..foo")
  mkdirSync(dotdotPrefixed)
  assert.equal(resolveWorkspacePath("..foo", ds5Root), dotdotPrefixed)
  rmSync(ds5Root, { recursive: true, force: true })
}
assert.equal(workspacePathsOverlap("/workspace", "/workspace/..foo"), true)
assert.equal(workspacePathsOverlap("/workspace/..foo", "/workspace"), true)
assert.equal(workspacePathsOverlap("/workspace/..foo", "/workspace/..bar"), false)

// WI#375 DS-3: bounded swap race — an attacker process swaps the parent
// component between a real directory and a symlink to an outside directory
// while the cron bootstrap walks it. A successful resolve must never land
// outside the root, and the outside directory must stay empty.
{
  const swapRoot = mkdtempSync(join(tmpdir(), "opencode2-swap-root-"))
  const swapOutside = mkdtempSync(join(tmpdir(), "opencode2-swap-outside-"))
  const linkPath = join(swapRoot, "missions")
  mkdirSync(linkPath)
  const attackerPath = join(swapRoot, "swap-attacker.cjs")
  writeFileSync(attackerPath, `
const fs = require("fs")
const [linkPath, outside] = process.argv.slice(2)
for (;;) {
  try { fs.rmSync(linkPath, { recursive: true, force: true }) } catch {}
  try { fs.symlinkSync(outside, linkPath) } catch {}
  try { fs.rmSync(linkPath, { recursive: true, force: true }) } catch {}
  try { fs.mkdirSync(linkPath) } catch {}
}
`)
  const attacker = spawn(process.execPath, [attackerPath, linkPath, swapOutside], { stdio: "ignore" })
  const cleanupError: { error: unknown } = { error: undefined }
  try {
    const context = { project_dir: "missions/x", cron_tick: { event: "cron.tick" } }
    const realRoot = realpathSync(swapRoot)
    // MR !1669 review IK-4: results are collected outside the try so a bare
    // catch can never swallow the escape assertion, and the returned path is
    // compared as text (it is already canonical — re-resolving it would race
    // the attacker and flake).
    let succeeded = 0
    const escaped: string[] = []
    for (let i = 0; i < 2000; i++) {
      let resolved: string | undefined
      try {
        resolved = resolveTaskWorkspace(context, swapRoot)
      } catch {
        // Swap races legitimately fail (ELOOP/ENOENT/redirect mismatch); the
        // invariant is that a success never lands outside the root.
      }
      if (resolved !== undefined) {
        if (resolved === realRoot || resolved.startsWith(realRoot + "/")) succeeded++
        else escaped.push(resolved)
      }
    }
    assert.deepEqual(escaped, [])
    assert.ok(succeeded > 0, "harness never completed a bootstrap — vacuous")
    assert.deepEqual(readdirSync(swapOutside), [])
  } finally {
    await stopAttackerAndClean(attacker, [swapRoot, swapOutside], cleanupError)
  }
  // The escape assertion above already ran inside the try; this only turns a
  // swallowed cleanup failure into a visible one when nothing else failed.
  if (cleanupError.error !== undefined) throw cleanupError.error
}

// WI#375 DS-1 / MR !1669 review IK-3: an in-root redirect raced between the
// descriptor walk and the path re-resolve must be refused (fstat(fd) vs
// stat(path) dev/ino compare). The decoy already contains "x", so without
// the compare a raced resolve returns root/decoy/x. The loop runs until the
// race window is hit once (a redirected success or the DS-1 refusal) or the
// time budget runs out, and every check happens outside the catch.
{
  const ds1Root = realpathSync(mkdtempSync(join(tmpdir(), "opencode2-ds1-root-")))
  const linkPath = join(ds1Root, "missions")
  const decoy = join(ds1Root, "decoy")
  mkdirSync(linkPath)
  mkdirSync(join(decoy, "x"), { recursive: true })
  const attackerPath = join(ds1Root, "ds1-attacker.cjs")
  writeFileSync(attackerPath, `
const fs = require("fs")
const [linkPath, decoy] = process.argv.slice(2)
for (;;) {
  try { fs.rmSync(linkPath, { recursive: true, force: true }) } catch {}
  try { fs.symlinkSync(decoy, linkPath) } catch {}
  try { fs.rmSync(linkPath, { recursive: true, force: true }) } catch {}
  try { fs.mkdirSync(linkPath) } catch {}
}
`)
  const attacker = spawn(process.execPath, [attackerPath, linkPath, decoy], { stdio: "ignore" })
  const redirected: string[] = []
  let refused = 0
  const cleanupError: { error: unknown } = { error: undefined }
  try {
    const deadline = Date.now() + 30000
    while (Date.now() < deadline) {
      try { if (lstatSync(linkPath).isSymbolicLink()) break } catch {}
    }
    const context = { project_dir: "missions/x", cron_tick: { event: "cron.tick" } }
    while (Date.now() < deadline && redirected.length === 0 && refused === 0) {
      let resolved = ""
      try {
        resolved = resolveTaskWorkspace(context, ds1Root)
      } catch (error) {
        if (String(error).includes("resolved path changed during bootstrap")) refused++
        continue
      }
      if (resolved.startsWith(decoy)) redirected.push(resolved)
    }
  } finally {
    await stopAttackerAndClean(attacker, [ds1Root], cleanupError)
  }
  assert.deepEqual(redirected, [])
  // WI#444: the refusal count is a harness liveness signal, not the security
  // property (that is the empty redirected list above); a quiet runner must
  // not fail CI on it.
  if (refused === 0) console.error("DS-1 race window never hit within the time budget (harness liveness only; no redirect was returned)")
  // Only reached when the redirect assertion above passed, so a swallowed
  // cleanup failure still fails the run without masking a redirect.
  if (cleanupError.error !== undefined) throw cleanupError.error
}

// WI#444: deterministic DS-1 pin — the injected hook fires between the
// descriptor walk and the re-resolve and swaps `missions` for a symlink to
// the decoy (which already contains "x"), so the dev/ino re-check must
// refuse on every run with no race window. Mutation target: removing the
// dev/ino compare returns the decoy path instead of throwing.
{
  const hookRoot = realpathSync(mkdtempSync(join(tmpdir(), "oc2-ds1-hook-")))
  const linkPath = join(hookRoot, "missions")
  const decoy = join(hookRoot, "decoy")
  mkdirSync(linkPath)
  mkdirSync(join(decoy, "x"), { recursive: true })
  try {
    let hookFired = 0
    const hook = () => {
      hookFired++
      rmSync(linkPath, { recursive: true, force: true })
      symlinkSync(decoy, linkPath)
    }
    const context = { project_dir: "missions/x", cron_tick: { event: "cron.tick" } }
    assert.throws(
      () => resolveTaskWorkspace(context, hookRoot, { beforeReresolve: hook }),
      (error: unknown) => {
        const message = String(error)
        assert.ok(message.includes("resolved path changed during bootstrap"),
          `expected the dev/ino refusal, got: ${message}`)
        assert.ok(message.includes("Transient workspace error for cron tick"),
          `refusal must classify transient (DS-2), got: ${message}`)
        return true
      },
    )
    assert.equal(hookFired, 1, "hook must fire exactly once")
    // The redirect is never returned: the decoy holds only its planted "x".
    assert.deepEqual(readdirSync(decoy), ["x"])
  } finally {
    rmSync(hookRoot, { recursive: true, force: true })
  }
}

// WI#449 NP-1 (run-170): EINVAL is a swap race in this bootstrap and
// must stay transient — realpathSync's lstat-then-readlink pair raises it when
// the task swaps a component from a symlink to a directory between the calls.
// This lane has no task-uid fchown (opencode2's credential split is WI#454's),
// so there is no permanent EINVAL source to carve out here.
assert.equal(isNonRetryableBootstrapErrno("EINVAL"), false,
  "the swap-race EINVAL must stay transient (DS-2, NP-1)")
for (const code of ["ENOTDIR", "ELOOP", "EACCES", "EPERM"]) {
  assert.equal(isNonRetryableBootstrapErrno(code), true, `${code} must stay permanent (DS-2)`)
}
for (const code of ["EMFILE", "ENFILE", "ENOMEM", "ENOSPC", "EDQUOT", "EIO", "ENOENT"]) {
  assert.equal(isNonRetryableBootstrapErrno(code), false, `${code} must stay transient (DS-2)`)
}
assert.equal(isNonRetryableBootstrapErrno(undefined), false, "an errno-less failure is transient")

console.log("workspace path expansion self-check passed")

// WI#1194 ordering pin, and the negative control the study note asked for: the
// teardown must wait for the child's real exit before it removes the root.
//
// The child arms a writer, and on SIGTERM takes a deliberately delayed exit:
// it keeps creating entries inside the root for a while after the signal, so
// the teardown ordering is observable instead of lucky. The control half runs
// the pre-fix ordering — signal, then remove immediately — and the root must
// come back, so this script fails if the wait is ever dropped. The second half
// runs the fixed teardown on the same shape and must leave nothing behind.
// The control child arms itself, so a signal that races its startup cannot
// make the control vacuous. (The ENOTEMPTY symptom itself is not portable:
// bun's `rmSync` retries internally, so the resurrection is asserted instead.)
const LATE_WRITER = `
const fs = require("fs")
const [target] = process.argv.slice(2)
process.on("SIGTERM", () => { setTimeout(() => process.exit(0), 1500) })
const arm = () => {
  setInterval(() => {
    try { fs.mkdirSync(target, { recursive: true }) } catch {}
  }, 1)
}
if (process.argv[3] === "arm") arm()
else process.on("SIGUSR2", arm)
setInterval(() => {}, 1000)
`

{
  const script = join(mkdtempSync(join(tmpdir(), "oc2-teardown-src-")), "late-writer.cjs")
  writeFileSync(script, LATE_WRITER)
  const sleep = (ms: number) => new Promise<void>((resolve) => { setTimeout(resolve, ms) })

  // Control: the pre-fix ordering. `kill()` is only a signal send, so the
  // child is still runnable and recreates the root behind the removal.
  const controlRoot = mkdtempSync(join(tmpdir(), "oc2-teardown-control-"))
  const control = spawn(process.execPath, [script, join(controlRoot, "late"), "arm"], { stdio: "ignore" })
  try {
    await sleep(250)
    control.kill("SIGTERM")
    rmSync(controlRoot, { recursive: true, force: true })
    await sleep(300)
    assert.ok(existsSync(controlRoot), "the pre-fix ordering must leave a child write behind")
  } finally {
    await killAndWait(control)
    rmSync(controlRoot, { recursive: true, force: true, maxRetries: 5, retryDelay: 20 })
  }

  // Fixed ordering: same child shape, but the teardown waits for `exit`.
  const root = mkdtempSync(join(tmpdir(), "oc2-teardown-order-"))
  const attacker = spawn(process.execPath, [script, join(root, "late")], { stdio: "ignore" })
  const cleanupError: { error: unknown } = { error: undefined }
  try {
    await sleep(250)
    attacker.kill("SIGUSR2")
  } finally {
    await stopAttackerAndClean(attacker, [root], cleanupError)
  }
  await sleep(300)
  assert.equal(cleanupError.error, undefined, `teardown raced the child: ${String(cleanupError.error)}`)
  assert.equal(existsSync(root), false, "the root must be gone once the child has exited")
}

// WI#1194: a cleanup failure must not replace the assertion failure that made
// the script fail — that masking is how a real containment escape could reach
// CI as a bare teardown error with no assertion in the trace. Both directories
// are still removed, and the original error survives.
{
  const root = mkdtempSync(join(tmpdir(), "oc2-cleanup-mask-"))
  const outside = mkdtempSync(join(tmpdir(), "oc2-cleanup-mask-outside-"))
  const attackerPath = join(root, "idle.cjs")
  writeFileSync(attackerPath, "setInterval(() => {}, 1000)\n")
  const attacker = spawn(process.execPath, [attackerPath], { stdio: "ignore" })
  const cleanupError: { error: unknown } = { error: undefined }
  let original: unknown
  try {
    try {
      await stopAttackerAndClean(attacker, ["bad\u0000path", root, outside], cleanupError)
      throw new Error("original assertion failure")
    } catch (error) {
      original = error
    }
  } finally {
    await killAndWait(attacker)
  }
  assert.match(String(original), /original assertion failure/)
  assert.notEqual(cleanupError.error, undefined, "the cleanup failure must still be recorded")
  assert.equal(existsSync(root), false, "the first directory must be removed despite the earlier failure")
  assert.equal(existsSync(outside), false, "every later directory must be removed too")
}
