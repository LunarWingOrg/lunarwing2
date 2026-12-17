import assert from "node:assert/strict"
import { execFileSync, spawn } from "node:child_process"
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"

import { expandWorkspacePath, isNonRetryableBootstrapErrno, resolveTaskWorkspace } from "./workspace_path"

const workspaceRoot = "/workspace"

// WI#1194: a signal send is not an exit. Bound both startup and teardown;
// neither a failed signal nor a deadline makes it safe to remove live roots.
async function bounded(event: Promise<void>, phase: string): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    await Promise.race([event, new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error(`attacker ${phase} timed out`)), 30_000)
    })])
  } finally {
    clearTimeout(timer)
  }
}

async function withAttacker(
  args: string[],
  directories: string[],
  exercise: (stop: () => Promise<void>) => void | Promise<void>,
  executable = process.execPath,
): Promise<number | null> {
  let safeToRemove = true
  let cleanupError: unknown
  let exitCode: number | null = null
  try {
    const child = spawn(executable, args, { stdio: ["ignore", "pipe", "inherit"] })
    safeToRemove = child.pid == null // spawn failed: no writer
    let stopping: Promise<void> | undefined
    const exited = new Promise<void>((resolve) => {
      child.once("exit", (code) => {
        safeToRemove = true
        exitCode = code
        if (!stopping) cleanupError ??= new Error("attacker exited unexpectedly")
        resolve()
      })
    })
    const ready = new Promise<void>((resolve, reject) => {
      child.on("error", (error) => { cleanupError ??= error; reject(error) })
      child.once("exit", () => reject(new Error("attacker exited before ready")))
      child.stdout.once("data", (data) => {
        if (String(data) === "R") resolve()
        else reject(new Error("invalid attacker readiness marker"))
      })
    })
    function signal(name: NodeJS.Signals) {
      try {
        if (!child.kill(name)) cleanupError ??= new Error(`attacker ${name} failed`)
      } catch (error) {
        cleanupError ??= error
      }
    }
    async function terminate() {
      signal("SIGTERM")
      const escalate = setTimeout(() => signal("SIGKILL"), 3_000)
      try {
        await bounded(exited, "exit")
      } finally {
        clearTimeout(escalate)
      }
    }
    const stop = () => stopping ??= terminate()
    try {
      await bounded(ready, "startup")
      await exercise(stop)
    } finally {
      if (!safeToRemove || stopping) {
        try {
          await stop()
        } catch (error) {
          cleanupError ??= error
          child.stdout.destroy()
          child.unref()
        }
      }
    }
  } finally {
    if (safeToRemove) {
      for (const directory of directories) {
        try {
          rmSync(directory, { recursive: true, force: true })
        } catch (error) {
          cleanupError ??= error
        }
      }
    }
  }
  // An exception from the containment check skips this line and wins.
  if (cleanupError !== undefined) throw cleanupError
  return exitCode
}

// Acknowledge a real swap before allowing the parent to exercise containment.
const SWAP_ATTACKER = `
const fs = require("fs")
const [linkPath, target] = process.argv.slice(2)
fs.rmSync(linkPath, { recursive: true })
fs.symlinkSync(target, linkPath)
fs.writeSync(1, "R")
for (;;) {
  try { fs.rmSync(linkPath, { recursive: true, force: true }) } catch {}
  try { fs.mkdirSync(linkPath) } catch {}
  try { fs.rmSync(linkPath, { recursive: true, force: true }) } catch {}
  try { fs.symlinkSync(target, linkPath) } catch {}
}
`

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
  writeFileSync(attackerPath, SWAP_ATTACKER)
  await withAttacker([attackerPath, linkPath, swapOutside], [swapRoot, swapOutside], () => {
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
  })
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
  writeFileSync(attackerPath, SWAP_ATTACKER)
  const redirected: string[] = []
  let refused = 0
  await withAttacker([attackerPath, linkPath, decoy], [ds1Root], () => {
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
    assert.deepEqual(redirected, [])
    // WI#444: the refusal count is a harness liveness signal, not the security
    // property (that is the empty redirected list above); a quiet runner must
    // not fail CI on it.
    if (refused === 0) console.error("DS-1 race window never hit within the time budget (harness liveness only; no redirect was returned)")
  })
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

// Arm the handler before acknowledging readiness. On SIGTERM, perform one
// final write only after the parent releases it. No concurrent directory walk.
const LATE_WRITER = `
const fs = require("fs")
const [target, release] = process.argv.slice(2)
process.on("SIGTERM", () => {
  function write() {
    if (!fs.existsSync(release)) return setTimeout(write, 5)
    fs.mkdirSync(target, { recursive: true })
    process.exit(0)
  }
  write()
})
setInterval(() => {}, 1000)
fs.writeSync(1, "R")
`

// teardown waits for a delayed child exit before removing the root (WI#1194)
{
  for (const control of [true, false]) {
    const source = mkdtempSync(join(tmpdir(), "oc-teardown-src-"))
    const root = join(source, "root")
    const late = join(root, "late")
    const release = join(source, "release")
    const script = join(source, "late-writer.cjs")
    mkdirSync(root)
    writeFileSync(script, LATE_WRITER)
    const code = await withAttacker([script, late, release], [root, source], async (stop) => {
      if (control) {
        // Old ordering: the writer cannot race rmSync, but will undo it.
        const exited = stop()
        rmSync(root, { recursive: true })
        writeFileSync(release, "")
        await exited
        assert.ok(existsSync(late), "the pre-fix ordering must leave a child write behind")
      } else {
        // The helper must wait until the armed child has written and exited.
        writeFileSync(release, "")
      }
    })
    assert.equal(code, 0, "the child must complete its final write")
    assert.equal(existsSync(source), false, "both root and script must be removed")
  }
}

// a failed attacker start fails the test (WI#1194)
{
  const root = mkdtempSync(join(tmpdir(), "oc-spawn-failure-"))
  let ran = false
  await assert.rejects(withAttacker([], [root], () => { ran = true }, join(root, "missing")))
  assert.equal(ran, false)
  assert.equal(existsSync(root), false)
}

// cleanup failure never masks the original failure, and both dirs are removed (WI#1194)
{
  const root = mkdtempSync(join(tmpdir(), "oc-cleanup-mask-"))
  const outside = mkdtempSync(join(tmpdir(), "oc-cleanup-mask-outside-"))
  const script = join(root, "idle.cjs")
  writeFileSync(script, 'setInterval(() => {}, 1000); require("fs").writeSync(1, "R")')
  const original = new Error("original assertion failure")
  await assert.rejects(
    withAttacker([script], ["bad\u0000path", root, outside], () => { throw original }),
    (error) => error === original,
  )
  assert.equal(existsSync(root), false)
  assert.equal(existsSync(outside), false)
}
