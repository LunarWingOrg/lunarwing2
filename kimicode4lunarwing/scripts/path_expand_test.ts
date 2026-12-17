import assert from "node:assert/strict"
import { execFileSync, spawn, type ChildProcess } from "node:child_process"
import { test } from "node:test"
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync, statSync, symlinkSync, writeFileSync, readFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { expandWorkspacePath, isNonRetryableBootstrapErrno, resolveWorkspacePath, resolveTaskWorkspace, workspacePathsOverlap } from "./workspace_path.js"

const workspaceRoot = "/workspace"

// WI#1194: a bare `child.kill("SIGKILL")` only queues the signal — the child
// stays runnable until the kernel reaps it and can still mkdir/symlink inside
// the temp root while the parent's `rmSync` walks it (ENOTEMPTY, job 259881).
// The teardown helpers below await the real `exit` event before removing
// anything, and never let a cleanup failure mask the test's own assertion.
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
 * for one that ignores it (the swap attacker, and the delayed-exit pin below);
 * the timeout bounds the wait itself.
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
 * a throw there replaces the assertion failure that made the test fail — which
 * is how a real containment escape can surface as a teardown ENOTEMPTY with no
 * assertion in the trace. When the body passed, a cleanup failure must still
 * fail the run (CI can see the dir left behind), so `cleanupError` is reported
 * after the `finally` rather than thrown from inside it.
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

test("expandWorkspacePath: ~ resolves to workspace root", () => {
  assert.equal(expandWorkspacePath("~", workspaceRoot), workspaceRoot)
})

test("expandWorkspacePath: ~/foo joins under root", () => {
  assert.equal(expandWorkspacePath("~/foo", workspaceRoot), "/workspace/foo")
})

test("expandWorkspacePath: absolute path preserved", () => {
  assert.equal(expandWorkspacePath("/srv/project", workspaceRoot), "/srv/project")
})

test("expandWorkspacePath: relative joined under root", () => {
  assert.equal(expandWorkspacePath("subdir", workspaceRoot), "/workspace/subdir")
})

test("expandWorkspacePath: ~user preserved literally", () => {
  assert.equal(expandWorkspacePath("~kimi/foo", workspaceRoot), "~kimi/foo")
})

test("resolveWorkspacePath: canonicalizes aliases for consistent locking", () => {
  const root = mkdtempSync(join(tmpdir(), "kimi-workspace-"))
  const project = join(root, "project")
  mkdirSync(project)
  symlinkSync(project, join(root, "alias"))
  assert.equal(resolveWorkspacePath("project", root), project)
  assert.equal(resolveWorkspacePath("alias", root), project)
})

test("resolveWorkspacePath: rejects traversal and escaping symlinks", () => {
  const root = mkdtempSync(join(tmpdir(), "kimi-workspace-"))
  const outside = mkdtempSync(join(tmpdir(), "kimi-outside-"))
  symlinkSync(outside, join(root, "escape"))
  assert.throws(() => resolveWorkspacePath("..", root), /escapes WORKSPACE_ROOT/)
  assert.throws(() => resolveWorkspacePath("escape", root), /escapes WORKSPACE_ROOT/)
})

test("resolveWorkspacePath: in-root '..' prefixed names are not escapes (WI#375 DS-5)", () => {
  const root = mkdtempSync(join(tmpdir(), "kimi-workspace-"))
  // `relative()` yields "..foo" for this in-root child; a startsWith("..")
  // escape predicate misclassifies it and rejects a legitimate path.
  const dotdotPrefixed = join(root, "..foo")
  mkdirSync(dotdotPrefixed)
  assert.equal(resolveWorkspacePath("..foo", root), dotdotPrefixed)
})

test("workspacePathsOverlap: in-root '..' prefixed names overlap (WI#375 DS-5)", () => {
  assert.equal(workspacePathsOverlap("/workspace", "/workspace/..foo"), true)
  assert.equal(workspacePathsOverlap("/workspace/..foo", "/workspace"), true)
  assert.equal(workspacePathsOverlap("/workspace/..foo", "/workspace/..bar"), false)
})

test("workspacePathsOverlap: rejects equal and parent-child workspaces only", () => {
  assert.equal(workspacePathsOverlap("/workspace/project", "/workspace/project"), true)
  assert.equal(workspacePathsOverlap("/workspace/project", "/workspace/project/src"), true)
  assert.equal(workspacePathsOverlap("/workspace/project/src", "/workspace/project"), true)
  assert.equal(workspacePathsOverlap("/workspace/project-a", "/workspace/project-b"), false)
})

console.log("path expand self-check passed")

test("cron bootstrap creates a missing default dir, preserves state, and confines all writes", () => {
  const root = mkdtempSync(join(tmpdir(), "kimi-cron-"))
  const outside = mkdtempSync(join(tmpdir(), "kimi-cron-outside-"))
  try {
    const context = { project_dir: "missions/pr-digest", cron_tick: { event: "cron.tick" } }
    assert.throws(() => resolveTaskWorkspace({ project_dir: context.project_dir }, root), /ENOENT/)
    assert.equal(existsSync(join(root, "missions")), false)
    const dir = resolveTaskWorkspace(context, root)
    assert.equal(dir, join(root, context.project_dir))
    writeFileSync(join(dir, "state"), "tick one")
    assert.equal(resolveTaskWorkspace(context, root), dir)
    assert.equal(readFileSync(join(dir, "state"), "utf8"), "tick one")
    symlinkSync(outside, join(root, "escape"))
    symlinkSync(join(root, "missing"), join(root, "dangling"))
    for (const project_dir of ["../outside/new", "/tmp/new", "~", "missions/../bad", "escape/new", "dangling/new"]) {
      assert.throws(() => resolveTaskWorkspace({ ...context, project_dir }, root), /Invalid workspace path/)
    }
    assert.equal(existsSync(join(outside, "new")), false)
    assert.equal(existsSync(join(root, "missing")), false)
  } finally {
    rmSync(root, { recursive: true, force: true })
    rmSync(outside, { recursive: true, force: true })
  }
})

test("cron bootstrap hands a newly created leaf to the task identity (WI#400 KW-4)", () => {
  // The bridge runs as root while the cron task runs under the separate task
  // uid; a freshly created leaf must be fchowned to the task identity or the
  // task cannot write its own project dir. LP-17 refuses a zero task id, so a
  // root runner (CI) hands the leaf to a fixed unprivileged identity instead
  // of its own; root may fchown to any id. A non-root runner keeps its own
  // ids (fchown to itself is permitted unprivileged), so this runs on dev
  // hosts and in-image alike.
  const uid = process.getuid!() === 0 ? 10002 : process.getuid!()
  const gid = process.getgid!() === 0 ? 10002 : process.getgid!()
  process.env.KIMI_TASK_UID = String(uid)
  process.env.KIMI_TASK_GID = String(gid)
  const root = mkdtempSync(join(tmpdir(), "kimi-cron-kw4-"))
  try {
    const context = { project_dir: "missions/kw4", cron_tick: { event: "cron.tick" } }
    const dir = resolveTaskWorkspace(context, root)
    const landed = statSync(dir)
    assert.equal(landed.uid, uid, "new leaf must be owned by the task uid")
    assert.equal(landed.gid, gid, "new leaf must be owned by the task gid")
    // A pre-existing leaf is never re-chowned: the second tick takes the
    // EEXIST path and leaves the identity untouched.
    assert.equal(resolveTaskWorkspace(context, root), dir)
  } finally {
    delete process.env.KIMI_TASK_UID
    delete process.env.KIMI_TASK_GID
    rmSync(root, { recursive: true, force: true })
  }
})

test("cron bootstrap hands created intermediates to the task identity too (WI#400 LD-6, root)", () => {
  // Root-only: the handoff targets a foreign uid, so only the root shape
  // (the CI lane and the in-image gate) can observe real ownership change.
  // A created INTERMEDIATE must be task-owned or the task cannot create
  // siblings under it; a pre-existing component keeps its owner.
  if (process.getuid!() !== 0) return
  const TASK_ID = 65534
  process.env.KIMI_TASK_UID = String(TASK_ID)
  process.env.KIMI_TASK_GID = String(TASK_ID)
  const root = mkdtempSync(join(tmpdir(), "kimi-cron-ld6-"))
  try {
    mkdirSync(join(root, "pre"), { mode: 0o755 })
    const dir = resolveTaskWorkspace(
      { project_dir: "pre/missions/kw4", cron_tick: { event: "cron.tick" } }, root)
    assert.equal(statSync(join(root, "pre")).uid, 0, "pre-existing component keeps its owner")
    assert.equal(statSync(join(root, "pre", "missions")).uid, TASK_ID,
      "created intermediate must be owned by the task uid")
    assert.equal(statSync(dir).uid, TASK_ID, "new leaf must be owned by the task uid")
  } finally {
    delete process.env.KIMI_TASK_UID
    delete process.env.KIMI_TASK_GID
    rmSync(root, { recursive: true, force: true })
  }
})

test("cron bootstrap with a foreign task identity fails closed (unprivileged)", () => {
  // The non-vacuous half: without the KW-4 fchown this bootstrap would
  // succeed silently. Unprivileged, the handoff to a foreign uid must fail
  // (EPERM → permanent "Invalid" wording). In-image the gate runs as root,
  // where the same handoff legitimately succeeds — the kimi-lane pin there
  // is the previous test.
  if (process.getuid!() === 0) return
  process.env.KIMI_TASK_UID = String(process.getuid!() + 1000)
  process.env.KIMI_TASK_GID = String(process.getgid!() + 1000)
  const root = mkdtempSync(join(tmpdir(), "kimi-cron-kw4-foreign-"))
  try {
    assert.throws(
      () => resolveTaskWorkspace({ project_dir: "missions/kw4", cron_tick: { event: "cron.tick" } }, root),
      /Invalid workspace path/,
    )
  } finally {
    delete process.env.KIMI_TASK_UID
    delete process.env.KIMI_TASK_GID
    rmSync(root, { recursive: true, force: true })
  }
})

test("cron bootstrap: a non-directory component is permanent and names the component", () => {  const root = mkdtempSync(join(tmpdir(), "kimi-cron-file-"))
  try {
    writeFileSync(join(root, "missions"), "not a directory")
    const context = { project_dir: "missions/pr-digest", cron_tick: { event: "cron.tick" } }
    // ENOTDIR is in the permanent set (DS-2), so the host abandons the tick
    // instead of retrying; the wrap names the failing component (DS-7).
    assert.throws(
      () => resolveTaskWorkspace(context, root),
      /Invalid workspace path for cron tick:.*component 'missions'.*ENOTDIR/,
    )
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test("cron bootstrap: a FIFO component fails fast as permanent (pins O_DIRECTORY)", () => {
  const root = mkdtempSync(join(tmpdir(), "kimi-cron-fifo-"))
  try {
    execFileSync("mkfifo", [join(root, "missions")])
    const context = { project_dir: "missions/x", cron_tick: { event: "cron.tick" } }
    // DS-3: with O_DIRECTORY the FIFO open fails fast with ENOTDIR; without it
    // the blocking FIFO open would hang the bridge event loop (surfacing only
    // via the outer test timeout — that hang is the mutation this pins).
    assert.throws(
      () => resolveTaskWorkspace(context, root),
      /Invalid workspace path for cron tick:.*component 'missions'.*ENOTDIR/,
    )
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

// WI#375 DS-3: bounded swap race — an attacker process swaps the parent
// component between a real directory and a symlink to an outside directory
// while the cron bootstrap walks it. A successful resolve must never land
// outside the root, and the outside directory must stay empty.
test("cron bootstrap swap race never escapes the root", async () => {
  const root = mkdtempSync(join(tmpdir(), "kimi-swap-root-"))
  const outside = mkdtempSync(join(tmpdir(), "kimi-swap-outside-"))
  const linkPath = join(root, "missions")
  mkdirSync(linkPath)
  // Plain JS attacker source (runs under node or bun): alternate missions
  // between a symlink to the outside dir and a real dir as fast as possible.
  const attackerPath = join(root, "swap-attacker.cjs")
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
  const attacker = spawn(process.execPath, [attackerPath, linkPath, outside], { stdio: "ignore" })
  const cleanupError: { error: unknown } = { error: undefined }
  try {
    const context = { project_dir: "missions/x", cron_tick: { event: "cron.tick" } }
    const realRoot = realpathSync(root)
    // MR !1669 review IK-4: results are collected outside the try so a bare
    // catch can never swallow the escape assertion, and the returned path is
    // compared as text (it is already canonical — re-resolving it would race
    // the attacker and flake).
    let succeeded = 0
    const escaped: string[] = []
    for (let i = 0; i < 2000; i++) {
      let resolved: string | undefined
      try {
        resolved = resolveTaskWorkspace(context, root)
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
    assert.deepEqual(readdirSync(outside), [])
  } finally {
    await stopAttackerAndClean(attacker, [root, outside], cleanupError)
  }
  // The escape assertion above already ran inside the try; this only turns a
  // swallowed cleanup failure into a visible one when nothing else failed.
  if (cleanupError.error !== undefined) throw cleanupError.error
})

// WI#375 DS-1 / MR !1669 review IK-3: an in-root redirect raced between the
// descriptor walk and the path re-resolve must be refused (fstat(fd) vs
// stat(path) dev/ino compare). The decoy already contains "x", so without
// the compare a raced resolve returns root/decoy/x. The loop runs until the
// race window is hit once (a redirected success or the DS-1 refusal) or the
// time budget runs out, and every check happens outside the catch.
test("cron bootstrap refuses an in-root redirect raced after the walk (DS-1)", async () => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "kimi-ds1-root-")))
  const linkPath = join(root, "missions")
  const decoy = join(root, "decoy")
  mkdirSync(linkPath)
  mkdirSync(join(decoy, "x"), { recursive: true })
  const attackerPath = join(root, "ds1-attacker.cjs")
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
        resolved = resolveTaskWorkspace(context, root)
      } catch (error) {
        if (String(error).includes("resolved path changed during bootstrap")) refused++
        continue
      }
      if (resolved.startsWith(decoy)) redirected.push(resolved)
    }
  } finally {
    await stopAttackerAndClean(attacker, [root], cleanupError)
  }
  assert.deepEqual(redirected, [])
  // WI#444: the refusal count is a harness liveness signal, not the security
  // property (that is the empty redirected list above); a quiet runner must
  // not fail CI on it.
  if (refused === 0) console.error("DS-1 race window never hit within the time budget (harness liveness only; no redirect was returned)")
  // Only reached when the redirect assertion above passed, so a swallowed
  // cleanup failure still fails the run without masking a redirect.
  if (cleanupError.error !== undefined) throw cleanupError.error
})

// WI#444: deterministic DS-1 pin — the injected hook fires between the
// descriptor walk and the re-resolve and swaps `missions` for a symlink to
// the decoy (which already contains "x"), so the dev/ino re-check must
// refuse on every run with no race window. Mutation target: removing the
// dev/ino compare returns the decoy path instead of throwing.
test("cron bootstrap refuses a hooked in-root redirect deterministically (WI#444)", () => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "kimi-ds1-hook-")))
  const linkPath = join(root, "missions")
  const decoy = join(root, "decoy")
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
      () => resolveTaskWorkspace(context, root, { beforeReresolve: hook }),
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
    rmSync(root, { recursive: true, force: true })
  }
})

test("cron bootstrap: EINVAL stays transient, the fchown EINVAL is permanent (WI#449 NP-1)", () => {
  // NP-1: a blanket EINVAL rule was wrong. realpathSync's lstat-then-readlink
  // pair raises EINVAL when the task swaps a component from a symlink to a
  // directory between the calls — the DS-2 swap race, which must stay
  // transient so the supervisor re-walks it.
  assert.equal(isNonRetryableBootstrapErrno("EINVAL"), false,
    "the swap-race EINVAL must stay transient (DS-2)")
  for (const code of ["ENOTDIR", "ELOOP", "EACCES", "EPERM"]) {
    assert.equal(isNonRetryableBootstrapErrno(code), true, `${code} stays permanent (DS-2)`)
  }
  for (const code of ["EMFILE", "ENFILE", "ENOMEM", "ENOSPC", "EDQUOT", "EIO", "ENOENT"]) {
    assert.equal(isNonRetryableBootstrapErrno(code), false, `${code} stays transient (DS-2)`)
  }
  assert.equal(isNonRetryableBootstrapErrno(undefined), false, "an errno-less failure is transient")
})

test("cron bootstrap: an unmapped task uid in fchown abandons the tick (WI#449 NP-1)", () => {
  // The one genuinely permanent EINVAL is classified at its source: fchown
  // onto an id this user namespace does not map. A host namespace maps every
  // id the suite can drop to, so the injected chown raises it instead.
  const root = realpathSync(mkdtempSync(join(tmpdir(), "lp16-kimi-")))
  const previous = { uid: process.env.KIMI_TASK_UID, gid: process.env.KIMI_TASK_GID }
  process.env.KIMI_TASK_UID = "12345"
  process.env.KIMI_TASK_GID = "12345"
  try {
    const context = { project_dir: "missions/x", cron_tick: { event: "cron.tick" } }
    assert.throws(
      () => resolveTaskWorkspace(context, root, {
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
  } finally {
    if (previous.uid === undefined) delete process.env.KIMI_TASK_UID
    else process.env.KIMI_TASK_UID = previous.uid
    if (previous.gid === undefined) delete process.env.KIMI_TASK_GID
    else process.env.KIMI_TASK_GID = previous.gid
    rmSync(root, { recursive: true, force: true })
  }
})

test("cron bootstrap: a non-EINVAL fchown failure stays transient (WI#449 NP-1)", () => {
  // Control: the source classifier must not launder other fchown errnos into
  // permanence — ENOSPC on a full volume is still worth a re-dispatch.
  const root = realpathSync(mkdtempSync(join(tmpdir(), "lp16-kimi-ctl-")))
  const previous = { uid: process.env.KIMI_TASK_UID, gid: process.env.KIMI_TASK_GID }
  process.env.KIMI_TASK_UID = "12345"
  process.env.KIMI_TASK_GID = "12345"
  try {
    const context = { project_dir: "missions/x", cron_tick: { event: "cron.tick" } }
    assert.throws(
      () => resolveTaskWorkspace(context, root, {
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
    if (previous.uid === undefined) delete process.env.KIMI_TASK_UID
    else process.env.KIMI_TASK_UID = previous.uid
    if (previous.gid === undefined) delete process.env.KIMI_TASK_GID
    else process.env.KIMI_TASK_GID = previous.gid
    rmSync(root, { recursive: true, force: true })
  }
})

// WI#1194 ordering pin, and the negative control the study note asked for: the
// teardown must wait for the child's real exit before it removes the root.
//
// The child ignores SIGTERM (a deliberately delayed exit) and, once armed with
// SIGUSR2, keeps creating entries inside its target, so the ordering is
// observable instead of lucky. The control half runs the pre-fix ordering —
// signal, then remove immediately — and must still hit ENOTEMPTY, so this test
// fails if the wait is ever dropped. The second half runs the fixed teardown
// on the same shape and must leave nothing behind.
const LATE_WRITER = `
const fs = require("fs")
const [target] = process.argv.slice(2)
process.on("SIGTERM", () => {})
process.on("SIGUSR2", () => {
  // The parent is already inside its teardown here: the kernel has not reaped
  // this process, so these entries land inside a walking rmSync.
  for (let i = 0; i < 200000; i++) {
    try { fs.mkdirSync(target + "-" + i) } catch {}
  }
})
setInterval(() => {}, 1000)
`

test("teardown waits for a delayed child exit before removing the root (WI#1194)", async () => {
  const script = join(mkdtempSync(join(tmpdir(), "kimi-teardown-src-")), "late-writer.cjs")
  writeFileSync(script, LATE_WRITER)
  const armed = () => new Promise<void>((resolve) => { setTimeout(resolve, 250).unref() })

  // Control: the pre-fix ordering. `kill()` is only a signal send, so the
  // child is still runnable while `rmSync` walks the root.
  const controlRoot = mkdtempSync(join(tmpdir(), "kimi-teardown-control-"))
  const control = spawn(process.execPath, [script, join(controlRoot, "late")], { stdio: "ignore" })
  let collisions = 0
  try {
    await armed()
    control.kill("SIGUSR2")
    control.kill("SIGTERM")
    for (let attempt = 0; attempt < 50 && collisions === 0; attempt++) {
      try {
        rmSync(controlRoot, { recursive: true, force: true })
      } catch {
        collisions++
      }
      mkdirSync(controlRoot, { recursive: true })
    }
  } finally {
    await killAndWait(control)
    rmSync(controlRoot, { recursive: true, force: true, maxRetries: 5, retryDelay: 20 })
  }
  assert.ok(collisions > 0, "the pre-fix ordering must collide with a child that outlives the signal")

  // Fixed ordering: same child shape, but the teardown waits for `exit`.
  const root = mkdtempSync(join(tmpdir(), "kimi-teardown-order-"))
  const attacker = spawn(process.execPath, [script, join(root, "late")], { stdio: "ignore" })
  const cleanupError: { error: unknown } = { error: undefined }
  try {
    await armed()
    attacker.kill("SIGUSR2")
  } finally {
    await stopAttackerAndClean(attacker, [root], cleanupError)
  }
  assert.equal(cleanupError.error, undefined, `teardown raced the child: ${String(cleanupError.error)}`)
  assert.equal(existsSync(root), false, "the root must be gone once the child has exited")
})

// WI#1194: a cleanup failure must not replace the assertion failure that made
// the test fail — that masking is how a real containment escape could reach CI
// as a bare teardown error with no assertion in the trace. Both directories
// are still removed, and the original error survives.
test("cleanup failure never masks the original failure, and both dirs are removed (WI#1194)", async () => {
  const root = mkdtempSync(join(tmpdir(), "kimi-cleanup-mask-"))
  const outside = mkdtempSync(join(tmpdir(), "kimi-cleanup-mask-outside-"))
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
})
