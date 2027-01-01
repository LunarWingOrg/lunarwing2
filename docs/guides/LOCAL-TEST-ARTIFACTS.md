# Disposable Local-Test Artifacts

Which untracked files in this repository are safe to delete, which ignore rule
covers each one, and how to remove them without touching anything tracked.

Everything listed here is **ignored by design**: it is a local build or test
byproduct, never a source file. Two rules govern the whole page:

- **Never hand-edit or delete anything under `ic/vendor/`.** It is pinned
  third-party source, committed in full. The global ignores explicitly
  re-include it (`ic/.gitignore`: `!vendor/**/target/`, `!vendor/**/*.wasm`),
  and a checkout should report **zero** ignored entries there. If it does not,
  something has drifted — stop and investigate rather than cleaning.
- **Prefer a targeted delete over a blanket `git clean -fdx`.** `git clean -x`
  also removes ignored files you may want to keep (`.env`, `.claude/`,
  `docs/reviews/open-mr-review-state.json`). Always dry-run first.

## Rust build output

| Path | Ignored by | Notes |
|---|---|---|
| `ic/target/` | `ic/.gitignore` → `target/` | The daemon workspace target dir. This is the large one — tens of GB after a debug or release build. |
| `ic/bridges/xmpp-bridge/target/` | `ic/.gitignore` → `target/` | Satellite crate under `ic/`. |
| `ic/channels-src/multica/target/` | `ic/.gitignore` → `target/` | Satellite crate. |
| `ic/tools-src/gitlab/target/` | `ic/.gitignore` → `target/` | Satellite crate. |
| `darkirc_channel_for_lunarwing/darkirc/target/` | root `.gitignore` → `target/` | Outside `ic/`, so the root rule applies. |
| `lunarwing_weechat_wss/weechat_relay/target/` | root `.gitignore` → `target/` | Same. |
| `pebble4lunarwing/target/` | root `.gitignore` → `target/` | Same. |

Both `target/` rules are unanchored, so they match a `target/` directory at any
depth. They deliberately do **not** reach into `ic/vendor/` — a vendored crate's
own `cc/src/target/*.rs` source is not build output and stays tracked.

Reclaim the space with `cargo clean`, which is safer than `rm -rf` because it
only ever removes a target directory:

```bash
# from ic/ — removes ic/target only
taskset -c 0-17 cargo clean

# one satellite crate only, without touching ic/target
taskset -c 0-17 cargo clean -p lunarwing_engine
```

`cargo clean` has no `-p`-style filter for a *directory*, so for the target
dirs outside `ic/` use an explicit path:

```bash
rm -rf pebble4lunarwing/target lunarwing_weechat_wss/weechat_relay/target \
       darkirc_channel_for_lunarwing/darkirc/target
```

Deleting a target dir is always safe — the next `cargo check`/`cargo test`
rebuilds it. It is expensive, not destructive.

## TypeScript build output in worker script directories

The Kimi and LunarDepth workers compile their `scripts/*.ts` in place: the
`tsconfig.json` in each sets `"outDir": "."` and `"rootDir": "."`, so `tsc`
emits a `.js` sibling next to every `.ts` source. Each worker's own
`.gitignore` covers exactly that shape:

| Path | Ignored by |
|---|---|
| `kimicode4lunarwing/scripts/*.js` | `kimicode4lunarwing/.gitignore` → `scripts/*.js` |
| `lunardepth4lunarwing/scripts/*.js` | `lunardepth4lunarwing/.gitignore` → `scripts/*.js` |
| `kimicode4lunarwing/scripts/node_modules/` | `kimicode4lunarwing/.gitignore` → `scripts/node_modules/` |
| `lunardepth4lunarwing/scripts/node_modules/` | `lunardepth4lunarwing/.gitignore` → `scripts/node_modules/` |
| `opencode2.4lunarwing/node_modules/`, `opencode4lunarwing/node_modules/`, `tui/node_modules/` | root `.gitignore` → `node_modules/` |

Two things to know before deleting these:

1. **The compiled `.js` is the thing the tests and the image run.** Kimi's
   `scripts/package.json` `test` script invokes `node --test … *.js`, and the
   `Dockerfile` runs `npx tsc -p tsconfig.json` in the builder stage. Delete
   the `.js` freely — it is regenerated — but rebuild with
   `npm run build` (or `npx tsc -p tsconfig.json`) from that `scripts/`
   directory before running the worker self-tests.
2. **`node_modules/` is never tracked (WI#488).** A committed dependency tree
   has no manifest/lockfile pinning it in-tree, so a prebuilt blob refresh
   would have no review surface. Restore it with `npm ci --ignore-scripts`
   from the directory holding the `package-lock.json`.

There is **no `.tsbuildinfo`** to clean: no `tsconfig.json` in this repository
sets `incremental` or `composite`. If you see one, it came from a tool outside
these configs and is not covered by any ignore rule — do not commit it.

Note that `opencode2.4lunarwing/scripts/` and `opencode4lunarwing/scripts/`
have **no `scripts/*.js` ignore rule**, because they do not compile in place:
`opencode4lunarwing/scripts/tsconfig.json` sets `"noEmit": true`, and
`opencode2.4lunarwing/scripts/tsconfig.sdk-surface.json` is a `noEmit` type
gate run inside the image builder. A stray `.js` in either directory is
therefore *not* ignored and would show up in `git status` — do not generate
one there.

## Python bytecode and caches

| Path | Ignored by |
|---|---|
| `**/__pycache__/` | root `.gitignore` and `ic/.gitignore` (`__pycache__/`, unanchored) |
| `**/*.pyc`, `**/*.pyo`, `**/*.pyd` | root `.gitignore` and `ic/.gitignore` |
| `**/.pytest_cache/` | pytest writes its own self-ignoring `.gitignore` (`*`) into the directory, so no repo-level rule is needed — `git check-ignore` reports that inner file |

Every Python tree in the repository accumulates these — `hermes_kawarimi/`,
`lunarwing_mt_onboard/`, `lunarwing_mt_onboard_web/`, the worker
`scripts/` directories, `ic/scripts/`, `ic/tests/e2e/`, `projects/computer-use/`
and the `.gitlab/` test helpers. All of it is regenerable and none of it is
imported as source.

```bash
# remove Python bytecode and caches anywhere in the tree
find . -path ./ic/vendor -prune -o \
  \( -name '__pycache__' -o -name '.pytest_cache' \) -type d -print0 |
  xargs -0 rm -rf
find . -path ./ic/vendor -prune -o -name '*.pyc' -type f -print0 | xargs -0 rm -f
```

The `-path ./ic/vendor -prune` guard matters: `ic/vendor/` contains Python
packages whose `__pycache__` directories are part of the committed tree or
would be re-created by an offline build, and deleting inside `vendor/` is
never sanctioned.

## Other ignored local-run artifacts

| Path | Ignored by | Notes |
|---|---|---|
| `ic/bench-results/` | `ic/.gitignore` → `bench-results/` | Local benchmark output; never committed. |
| `ic/coverage/` | `ic/.gitignore` → `/coverage/` | Anchored to `ic/`. |
| `ic/**/*.wasm` | `ic/.gitignore` → `*.wasm` | WASM extension build output, loaded from disk rather than bundled. Vendored `.wasm` fixtures are re-included by `!vendor/**/*.wasm`. |
| `ic/trace_*.json` | `ic/.gitignore` → `trace_*.json` | Local trace captures. |
| `junit-*.xml` (repo root) | root `.gitignore` | Generated CI JUnit reports. |
| `.ci-bin/`, `.ci-cache/` | root `.gitignore` (anchored) | Local CI scratch. |
| `.venv-kawarimi/` | root `.gitignore` (anchored) | Local venv for the Hermes import tooling. |

## Checking before you delete

`git status --ignored` lists every ignored entry in the worktree; a clean
checkout shows nothing but the categories above. `git check-ignore -v <path>`
names the exact rule that covers a file, which is the reliable way to answer
"is this disposable?" for anything not listed here:

```bash
git check-ignore -v kimicode4lunarwing/scripts/kimi_task_executor.js
# kimicode4lunarwing/.gitignore:8:scripts/*.js
```

A path that `git check-ignore` does **not** report is not covered by the ignore
policy. Do not delete it on the assumption that it is build output — it will
show up as an untracked change, and the fix is a `.gitignore` entry, not a
cleanup.

## What is *not* disposable

Do not delete these, even though they look like build byproducts:

- **`ic/vendor/`** — pinned third-party source, committed in full. Refresh it
  only through `ic/scripts/refresh-vendor.sh`.
- **`.env`, `.env.local`, `.env.*`** — ignored because they are secret-bearing,
  not because they are disposable.
- **`ic/.cargo/config.toml`** — tracked; the ignore rules around it
  (`.cargo/advisory-dbs/`, `.cargo/git/`, `.cargo/registry/`) exclude only the
  caches an integration-test checkout accumulates, never the config.
- **`docs/reviews/open-mr-review-state.json`** — per-host review-loop state.

## Related

- `AGENTS.md` (repo root and `ic/`) — the build constraints, the vendor
  boundary, and the `ic/scripts/vendor-artifact-guard.sh` behavior for patched
  vendored crates.
- `docs/guides/CONTRIBUTOR-ONBOARDING.md` — the shortest path from clone to
  merged MR.
