import assert from "node:assert/strict"
import { execFileSync, spawn } from "node:child_process"
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"

import { expandWorkspacePath, isNonRetryableBootstrapErrno, resolveWorkspacePath, resolveTaskWorkspace, workspacePathsOverlap } from "./workspace_path"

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
  const ds1Root = realpathSync(mkdtempSync(join(tmpdir(), "opencode2-ds1-root-")))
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
    const source = mkdtempSync(join(tmpdir(), "oc2-teardown-src-"))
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
  const root = mkdtempSync(join(tmpdir(), "oc2-spawn-failure-"))
  let ran = false
  await assert.rejects(withAttacker([], [root], () => { ran = true }, join(root, "missing")))
  assert.equal(ran, false)
  assert.equal(existsSync(root), false)
}

// cleanup failure never masks the original failure, and both dirs are removed (WI#1194)
{
  const root = mkdtempSync(join(tmpdir(), "oc2-cleanup-mask-"))
  const outside = mkdtempSync(join(tmpdir(), "oc2-cleanup-mask-outside-"))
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
