import assert from "node:assert/strict"
import { execFileSync, spawn } from "node:child_process"
import { test } from "node:test"
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync, statSync, symlinkSync, writeFileSync, readFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { expandWorkspacePath, isNonRetryableBootstrapErrno, resolveWorkspacePath, resolveTaskWorkspace, workspacePathsOverlap } from "./workspace_path.js"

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

test("resolveWorkspacePath: canonicalizes aliases for consistent locking", (t) => {
  const root = mkdtempSync(join(tmpdir(), "kimi-workspace-"))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const project = join(root, "project")
  mkdirSync(project)
  symlinkSync(project, join(root, "alias"))
  assert.equal(resolveWorkspacePath("project", root), project)
  assert.equal(resolveWorkspacePath("alias", root), project)
})

test("resolveWorkspacePath: rejects traversal and escaping symlinks", (t) => {
  const root = mkdtempSync(join(tmpdir(), "kimi-workspace-"))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const outside = mkdtempSync(join(tmpdir(), "kimi-outside-"))
  t.after(() => rmSync(outside, { recursive: true, force: true }))
  symlinkSync(outside, join(root, "escape"))
  assert.throws(() => resolveWorkspacePath("..", root), /escapes WORKSPACE_ROOT/)
  assert.throws(() => resolveWorkspacePath("escape", root), /escapes WORKSPACE_ROOT/)
})

test("resolveWorkspacePath: in-root '..' prefixed names are not escapes (WI#375 DS-5)", (t) => {
  const root = mkdtempSync(join(tmpdir(), "kimi-workspace-"))
  t.after(() => rmSync(root, { recursive: true, force: true }))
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
  writeFileSync(attackerPath, SWAP_ATTACKER)
  await withAttacker([attackerPath, linkPath, outside], [root, outside], () => {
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
  })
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
  writeFileSync(attackerPath, SWAP_ATTACKER)
  const redirected: string[] = []
  let refused = 0
  await withAttacker([attackerPath, linkPath, decoy], [root], () => {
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
    assert.deepEqual(redirected, [])
    // WI#444: the refusal count is a harness liveness signal, not the security
    // property (that is the empty redirected list above); a quiet runner must
    // not fail CI on it.
    if (refused === 0) console.error("DS-1 race window never hit within the time budget (harness liveness only; no redirect was returned)")
  })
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

test("teardown waits for a delayed child exit before removing the root (WI#1194)", async () => {
  for (const control of [true, false]) {
    const source = mkdtempSync(join(tmpdir(), "kimi-teardown-src-"))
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
})

test("a failed attacker start fails the test (WI#1194)", async () => {
  const root = mkdtempSync(join(tmpdir(), "kimi-spawn-failure-"))
  let ran = false
  await assert.rejects(withAttacker([], [root], () => { ran = true }, join(root, "missing")))
  assert.equal(ran, false)
  assert.equal(existsSync(root), false)
})

test("cleanup failure never masks the original failure, and both dirs are removed (WI#1194)", async () => {
  const root = mkdtempSync(join(tmpdir(), "kimi-cleanup-mask-"))
  const outside = mkdtempSync(join(tmpdir(), "kimi-cleanup-mask-outside-"))
  const script = join(root, "idle.cjs")
  writeFileSync(script, 'setInterval(() => {}, 1000); require("fs").writeSync(1, "R")')
  const original = new Error("original assertion failure")
  await assert.rejects(
    withAttacker([script], ["bad\u0000path", root, outside], () => { throw original }),
    (error) => error === original,
  )
  assert.equal(existsSync(root), false)
  assert.equal(existsSync(outside), false)
})
