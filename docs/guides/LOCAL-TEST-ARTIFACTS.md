# Disposable Local-Test Artifacts

Which untracked files in this repository are safe to delete, which ignore rule
covers each one, and how to remove them without touching anything tracked.

An ignore rule alone cannot tell you whether a file is disposable. Two
rules govern the whole page:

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
| `ic/tools-src/gitlab/target/` | `ic/tools-src/.gitignore` → `target/` | Satellite crate. |
| `darkirc_channel_for_lunarwing/darkirc/target/` | root `.gitignore` → `target/` | Outside `ic/`, so the root rule applies. |
| `lunarwing_weechat_wss/weechat_relay/target/` | `lunarwing_weechat_wss/.gitignore` → `target` | Local rule takes precedence. |
| `pebble4lunarwing/target/` | root `.gitignore` → `target/` | Separate Pebble worker build output. |

The root and `ic/` rules match `target/` directories at any depth, subject
to more specific rules. `ic/.gitignore` explicitly re-includes vendored
paths such as `ic/vendor/cc-*/src/target/*.rs`, which contain Rust source.

From `ic/`, choose one of these previews. Check the paths and confirm no
other build or deployment depends on the output before repeating the chosen
command without `--dry-run`. The workspace shares `ic/target/` by default;
`CARGO_TARGET_DIR` or Cargo configuration can redirect it.

```bash
# All output in the workspace target directory
taskset -c 0-11 cargo clean --dry-run --verbose

# Only this workspace member's artifacts in the same target directory
taskset -c 0-11 cargo clean -p lunarwing_engine --dry-run --verbose
```

`lunarwing_engine` belongs to the workspace in `ic/Cargo.toml`. To clean
a separate workspace such as `pebble4lunarwing/`, run the first preview
from that workspace and verify its target directory independently.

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
| `opencode2.4lunarwing/node_modules/` | root `.gitignore` → `node_modules/` |
| `opencode4lunarwing/node_modules/`, `tui/node_modules/` | The respective project's `.gitignore` → `node_modules/` |

Kimi and LunarDepth run the compiled `.js` in their tests and images.
Before deleting a file, confirm that it was generated from its `.ts` sibling.
Rebuild with `npm run build` in that worker's `scripts/` directory before
running the tests. Neither script configuration enables incremental builds
or normally produces `.tsbuildinfo`.

Keep `node_modules/` out of version control (WI#488). If you removed it
from either of those two `scripts/` directories, restore dependencies there
with `npm ci --ignore-scripts` using the committed `package-lock.json`.
Other projects have their own install procedures. For example, `tui/` and
`opencode4lunarwing/` use `bun.lock`.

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
| `**/.pytest_cache/` | pytest normally writes `*` to `.pytest_cache/.gitignore`. Check a file inside the cache to see that rule. |

Preview bytecode and cache directories from the repository root. Limit the
search to the trees you tested. For example:

```bash
find hermes_kawarimi ic/scripts -type d \
  \( -name '__pycache__' -o -name '.pytest_cache' \) -print -prune \
  -o -type f -name '*.pyc' -print
```

Remove only confirmed generated paths from that list. For example, after
checking that it contains only local bytecode, `rm -rf -- hermes_kawarimi/__pycache__`
clears that cache. Keep `ic/vendor/` outside the search. A `.pyd` can be a
native extension; verify how to rebuild it before removing it.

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

`git status --ignored` shows ignored paths. `git check-ignore -v <path>`
identifies the rule covering a file. Verify that the file is generated and
can be rebuilt before deleting it. Ignored paths can also hold private
configuration or persistent state.

```bash
git check-ignore -v kimicode4lunarwing/scripts/kimi_task_executor.js
# kimicode4lunarwing/.gitignore:8:scripts/*.js
```

If `git check-ignore` prints nothing, check `git ls-files -- <path>` and
`git status --short -- <path>`. Leave tracked files and unfamiliar
untracked files alone.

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
