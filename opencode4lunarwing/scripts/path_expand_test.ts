import assert from "node:assert/strict"
import { execFileSync, spawn, type ChildProcess } from "node:child_process"
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"

import { expandWorkspacePath, isNonRetryableBootstrapErrno, resolveTaskWorkspace } from "./workspace_path"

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

console.log("workspace path expansion self-check passed")

const root = mkdtempSync(join(tmpdir(), "oc-cron-"))
const outside = mkdtempSync(join(tmpdir(), "oc-cron-outside-"))
try {
  const context = { project_dir: "missions/default", cron_tick: { event: "cron.tick" } }
  resolveTaskWorkspace({ project_dir: context.project_dir }, root)
  assert.equal(existsSync(join(root, "missions")), false)
  assert.equal(resolveTaskWorkspace(context, root), join(root, context.project_dir))
  assert.equal(resolveTaskWorkspace(context, root), join(root, context.project_dir))
  symlinkSync(outside, join(root, "escape"))
  for (const project_dir of ["../bad", "/tmp/bad", "~", "missions/../bad", "escape/new"]) {
    assert.throws(() => resolveTaskWorkspace({ ...context, project_dir }, root), /Invalid workspace path/)
  }
  assert.equal(existsSync(join(outside, "new")), false)
  // DS-2/DS-7: a non-directory component is a permanent failure naming the component.
  const fileRoot = mkdtempSync(join(tmpdir(), "oc-cron-file-"))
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
  rmSync(outside, { recursive: true, force: true })
}

// WI#400 run-164 KW-4: the bridge runs as root while the cron task runs
// under the separate task uid; a freshly created leaf must be fchowned to
// the task identity or the task cannot write its own project dir. LP-17
// refuses a zero task id, so a root runner (CI) hands the leaf to a fixed
// unprivileged identity instead of its own; root may fchown to any id. A
// non-root runner keeps its own ids (fchown to itself is permitted
// unprivileged), so this runs on dev hosts and in-image alike.
{
  const uid = process.getuid!() === 0 ? 10002 : process.getuid!()
  const gid = process.getgid!() === 0 ? 10002 : process.getgid!()
  process.env.OPENCODE_TASK_UID = String(uid)
  process.env.OPENCODE_TASK_GID = String(gid)
  const kw4Root = mkdtempSync(join(tmpdir(), "oc-cron-kw4-"))
  try {
    const context = { project_dir: "missions/kw4", cron_tick: { event: "cron.tick" } }
    const dir = resolveTaskWorkspace(context, kw4Root)
    const landed = statSync(dir)
    assert.equal(landed.uid, uid, "new leaf must be owned by the task uid")
    assert.equal(landed.gid, gid, "new leaf must be owned by the task gid")
    // A pre-existing leaf is never re-chowned: the second tick takes the
    // EEXIST path and leaves the identity untouched.
    assert.equal(resolveTaskWorkspace(context, kw4Root), dir)
  } finally {
    delete process.env.OPENCODE_TASK_UID
    delete process.env.OPENCODE_TASK_GID
    rmSync(kw4Root, { recursive: true, force: true })
  }
}

// WI#400 LD-6 (root-only): a created INTERMEDIATE must be handed to the
// task identity as well, or the task cannot create siblings under it; a
// pre-existing component keeps its owner. The handoff targets a foreign
// uid, so only the root shape (CI lane and in-image gate) can observe it.
if (process.getuid!() === 0) {
  const TASK_ID = 65534
  process.env.OPENCODE_TASK_UID = String(TASK_ID)
  process.env.OPENCODE_TASK_GID = String(TASK_ID)
  const ld6Root = mkdtempSync(join(tmpdir(), "oc-cron-ld6-"))
  try {
    mkdirSync(join(ld6Root, "pre"), { mode: 0o755 })
    const dir = resolveTaskWorkspace(
      { project_dir: "pre/missions/kw4", cron_tick: { event: "cron.tick" } }, ld6Root)
    assert.equal(statSync(join(ld6Root, "pre")).uid, 0, "pre-existing component keeps its owner")
    assert.equal(statSync(join(ld6Root, "pre", "missions")).uid, TASK_ID,
      "created intermediate must be owned by the task uid")
    assert.equal(statSync(dir).uid, TASK_ID, "new leaf must be owned by the task uid")
  } finally {
    delete process.env.OPENCODE_TASK_UID
    delete process.env.OPENCODE_TASK_GID
    rmSync(ld6Root, { recursive: true, force: true })
  }
}

// The non-vacuous half: without the KW-4 fchown this bootstrap would succeed
// silently. Unprivileged, the handoff to a foreign uid must fail (EPERM →
// permanent "Invalid" wording). In-image the gate runs as root, where the
// same handoff legitimately succeeds (covered by the previous block).
if (process.getuid!() !== 0) {
  process.env.OPENCODE_TASK_UID = String(process.getuid!() + 1000)
  process.env.OPENCODE_TASK_GID = String(process.getgid!() + 1000)
  const kw4ForeignRoot = mkdtempSync(join(tmpdir(), "oc-cron-kw4-foreign-"))
  try {
    assert.throws(
      () => resolveTaskWorkspace({ project_dir: "missions/kw4", cron_tick: { event: "cron.tick" } }, kw4ForeignRoot),
      /Invalid workspace path/,
    )
  } finally {
    delete process.env.OPENCODE_TASK_UID
    delete process.env.OPENCODE_TASK_GID
    rmSync(kw4ForeignRoot, { recursive: true, force: true })
  }
}

// WI#375 DS-3: bounded swap race — an attacker process swaps the parent
// component between a real directory and a symlink to an outside directory
// while the cron bootstrap walks it. A successful resolve must never land
// outside the root, and the outside directory must stay empty.
{
  const swapRoot = mkdtempSync(join(tmpdir(), "oc-swap-root-"))
  const swapOutside = mkdtempSync(join(tmpdir(), "oc-swap-outside-"))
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
  const ds1Root = realpathSync(mkdtempSync(join(tmpdir(), "oc-ds1-root-")))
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
  const hookRoot = realpathSync(mkdtempSync(join(tmpdir(), "oc-ds1-hook-")))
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
// must stay transient. realpathSync's lstat-then-readlink pair raises EINVAL
// when the task swaps a component from a symlink to a directory between the
// two calls — abandoning the tick there would contradict DS-1's re-walk rule.
// The one permanent EINVAL, fchown onto an unmapped task uid, is classified at
// its source below.
assert.equal(isNonRetryableBootstrapErrno("EINVAL"), false,
  "the swap-race EINVAL must stay transient (DS-2, NP-1)")
for (const code of ["ENOTDIR", "ELOOP", "EACCES", "EPERM"]) {
  assert.equal(isNonRetryableBootstrapErrno(code), true, `${code} must stay permanent (DS-2)`)
}
for (const code of ["EMFILE", "ENFILE", "ENOMEM", "ENOSPC", "EDQUOT", "EIO", "ENOENT"]) {
  assert.equal(isNonRetryableBootstrapErrno(code), false, `${code} must stay transient (DS-2)`)
}
assert.equal(isNonRetryableBootstrapErrno(undefined), false, "an errno-less failure is transient")

// The unmapped-task-uid EINVAL IS permanent, classified where fchown raises it.
// A host user namespace maps every id the suite can drop to, so the injected
// chown raises the errno instead.
{
  const root = realpathSync(mkdtempSync(join(tmpdir(), "lp16-opencode-")))
  const previous = { uid: process.env.OPENCODE_TASK_UID, gid: process.env.OPENCODE_TASK_GID }
  process.env.OPENCODE_TASK_UID = "12345"
  process.env.OPENCODE_TASK_GID = "12345"
  try {
    assert.throws(
      () => resolveTaskWorkspace({ project_dir: "missions/x", cron_tick: { event: "cron.tick" } }, root, {
        chown: () => {
          const error = new Error("invalid argument, chown") as NodeJS.ErrnoException
          error.code = "EINVAL"
          throw error
        },
      }),
      (error: unknown) => {
        const message = String(error)
        assert.ok(message.includes("Invalid workspace path for cron tick"),
          `the unmapped-uid fchown EINVAL must be permanent, got: ${message}`)
        assert.ok(message.includes("unmapped in this user namespace"),
          `the refusal must name the unmapped id, got: ${message}`)
        return true
      },
    )
    // Control: another fchown errno must stay transient.
    assert.throws(
      () => resolveTaskWorkspace({ project_dir: "missions/x", cron_tick: { event: "cron.tick" } }, root, {
        chown: () => {
          const error = new Error("no space left on device, chown") as NodeJS.ErrnoException
          error.code = "ENOSPC"
          throw error
        },
      }),
      (error: unknown) => {
        const message = String(error)
        assert.ok(message.includes("Transient workspace error for cron tick"),
          `a non-EINVAL fchown failure must stay transient, got: ${message}`)
        return true
      },
    )
  } finally {
    if (previous.uid === undefined) delete process.env.OPENCODE_TASK_UID
    else process.env.OPENCODE_TASK_UID = previous.uid
    if (previous.gid === undefined) delete process.env.OPENCODE_TASK_GID
    else process.env.OPENCODE_TASK_GID = previous.gid
    rmSync(root, { recursive: true, force: true })
  }
}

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
  const script = join(mkdtempSync(join(tmpdir(), "oc-teardown-src-")), "late-writer.cjs")
  writeFileSync(script, LATE_WRITER)
  const sleep = (ms: number) => new Promise<void>((resolve) => { setTimeout(resolve, ms) })

  // Control: the pre-fix ordering. `kill()` is only a signal send, so the
  // child is still runnable and recreates the root behind the removal.
  const controlRoot = mkdtempSync(join(tmpdir(), "oc-teardown-control-"))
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
  const root = mkdtempSync(join(tmpdir(), "oc-teardown-order-"))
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
  const root = mkdtempSync(join(tmpdir(), "oc-cleanup-mask-"))
  const outside = mkdtempSync(join(tmpdir(), "oc-cleanup-mask-outside-"))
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
