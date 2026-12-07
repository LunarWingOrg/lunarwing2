#!/usr/bin/env bash
# Regenerate the committed registry and git vendor dir (ic/vendor/), assert the
# result still matches the committed lockfiles set-wise, and re-verify the
# vendored set against the RustSec advisory database before merge.
#
# Usage: scripts/refresh-vendor.sh [--prune-removed] [--prune-version name@version]... [extra cargo-vendor args...]
#
# Notes:
#   - Vendors the ic workspace plus every tracked satellite lockfile root
#     under ic/ (bridges, channels-src, tools, test fixtures). Root-level
#     satellites outside ic/ (pebble, replv2git, sidecars, ...) are NOT
#     source-replaced and are intentionally out of scope.
#   - --no-delete protects the pre-vendored path dependencies
#     (vendor/libsignal-protocol, vendor/libsignal-protocol-sys) which the ic
#     manifest path-depends on (ic/Cargo.toml); cargo vendor never rewrites
#     path dependencies, and without --no-delete it would delete them.
#   - vendor/rig-core carries a LOCAL PATCH (WI#292 finish_reason
#     pass-through, see vendor/rig-core/LUNARWING-PATCH.md). cargo vendor
#     regenerates it from crates.io on every run, wiping the patch, so this
#     script verifies the patch before vendoring and restores the committed
#     patched tree from git afterwards — also when cargo vendor itself fails
#     or is interrupted (anything short of SIGKILL), so the patch is not left
#     wiped. The one case that still fails loudly is a rig-core version bump:
#     re-apply the patch onto the new sources and commit it first
#     (LUNARWING-PATCH.md describes the flow).
#   - vendor/reqwest is NOT in use: reqwest is selected through [patch.crates-io]
#     from patches/reqwest (WI#1073, algorithm telemetry). It is kept as the
#     pristine re-apply base when the pin moves, so the set check tolerates it
#     and its version is compared against patches/reqwest.
#   - The post-vendor set check compares vendor/ against the committed Cargo.lock
#     files (the approved pins), never re-resolving them. By default any stray
#     fails the check. --prune-removed explicitly removes crate names absent
#     from every lock; superseded versions of locked crates always remain.
#     --prune-version removes one named superseded version after proving that
#     exact name/version is absent from every synced lock.
set -euo pipefail

prune_removed=0
prune_versions=()
while (($#)); do
  case "$1" in
    --prune-removed)
      prune_removed=1
      shift
      ;;
    --prune-version)
      if (($# < 2)); then
        echo "refresh-vendor: --prune-version requires name@version" >&2
        exit 2
      fi
      prune_versions+=("$2")
      shift 2
      ;;
    *)
      break
      ;;
  esac
done

cd "$(dirname "$0")/.."

VENDOR_DIR=vendor

SYNC_MANIFESTS=(
  bridges/xmpp-bridge/Cargo.toml
  channels-src/darkirc/Cargo.toml
  channels-src/multica/Cargo.toml
  channels-src/weechat/Cargo.toml
  channels-src/xmpp/Cargo.toml
  lunarwing-gotify-tool/Cargo.toml
  openclaw-ports/xmpp/bridge/Cargo.toml
  tests/fixtures/test-echo-tool/Cargo.toml
  tools-src/cavepony/Cargo.toml
  tools-src/gitlab/Cargo.toml
  tools-src/gotify/Cargo.toml
  tools-src/llm-context/Cargo.toml
  tools-src/multica-bridge/Cargo.toml
  tools-src/ssh/Cargo.toml
  tools-src/vision-analyze/Cargo.toml
  tools-src/voice-transcribe/Cargo.toml
  tools-src/web-search/Cargo.toml
  unix-socket-client/Cargo.toml
)

sync_args=()
lockfiles=(Cargo.lock)
for manifest in "${SYNC_MANIFESTS[@]}"; do
  lock="${manifest%/Cargo.toml}/Cargo.lock"
  if [[ ! -f "$lock" ]]; then
    echo "refresh-vendor: skipping $manifest (no Cargo.lock present)" >&2
    continue
  fi
  sync_args+=(--sync "$manifest")
  lockfiles+=("$lock")
done

# A new or changed locked git source needs an explicit source replacement
# before cargo vendor is allowed to resolve or download it.
python3 scripts/check-vendor-git-sources.py

# --- WI#292 rig-core patch guard (pre-vendor) ---
# vendor/rig-core carries a LOCAL PATCH (finish_reason pass-through) that
# cargo vendor silently overwrites with pristine crates.io sources on every
# run. The post-vendor step below restores the committed patched tree from
# git, so the patch must be committed and the directory clean before we start.
RIGCORE_DIR="$VENDOR_DIR/rig-core"
RIGCORE_MARKER="LUNARWING_WI292_FINISH_REASON_PATCH"
# Every runtime file the patch touches carries the marker; all of them are
# checked, not one sentinel, because a committed hand-revert of a single
# sibling file would otherwise pass while the patch is half-missing at runtime
# (WI#294 residual). The sixth patched file,
# src/test_utils/internal_streaming_profiles.rs, is #[cfg(test)]-only and
# carries no marker. Keep in sync with "Patched files" in
# vendor/rig-core/LUNARWING-PATCH.md.
RIGCORE_MARKER_FILES=(
  src/completion/request.rs
  src/http_client/mod.rs
  src/providers/copilot/mod.rs
  src/providers/internal/openai_chat_completions_compatible.rs
  src/providers/openai/completion/mod.rs
  src/providers/openai/completion/streaming.rs
)

# Print each marker-bearing rig-core file that lacks the WI#292 marker.
rigcore_unpatched_files() {
  local rel
  for rel in "${RIGCORE_MARKER_FILES[@]}"; do
    if ! grep -q "$RIGCORE_MARKER" "$RIGCORE_DIR/$rel" 2>/dev/null; then
      printf '  %s/%s\n' "$RIGCORE_DIR" "$rel"
    fi
  done
}

rigcore_dirty="$(git status --porcelain -- "$RIGCORE_DIR")"
if [[ -n "$rigcore_dirty" ]]; then
  echo "refresh-vendor: ERROR $RIGCORE_DIR has uncommitted changes." >&2
  echo "  The post-vendor step restores the committed patch from git, which would" >&2
  echo "  overwrite them. Commit or stash the rig-core patch first, then re-run." >&2
  echo "  If they are left over from an earlier refresh (e.g. one stopped at a rig-core" >&2
  echo "  version bump), re-apply the patch onto the new sources and commit, or back the" >&2
  echo "  bump out of the lockfiles and discard them from the repo root with:" >&2
  echo "    git checkout HEAD -- ic/$RIGCORE_DIR && git clean -fd -- ic/$RIGCORE_DIR" >&2
  exit 1
fi
rigcore_unpatched="$(rigcore_unpatched_files)"
if [[ -n "$rigcore_unpatched" ]]; then
  echo "refresh-vendor: ERROR rig-core local patch (WI#292 finish_reason pass-through) is missing from:" >&2
  echo "$rigcore_unpatched" >&2
  echo "  Re-apply it and commit (see vendor/rig-core/LUNARWING-PATCH.md and git history), then re-run." >&2
  exit 1
fi
# A marker-bearing file missing from RIGCORE_MARKER_FILES would escape the
# check above; flag the list drift without failing the refresh. The scan walks
# the whole crate, not just src/ (a patch hunk can land in build.rs, tests/ or
# examples/); LUNARWING-PATCH.md only documents the marker and is skipped.
while IFS= read -r marked; do
  rel="${marked#"$RIGCORE_DIR"/}"
  if [[ "$rel" == LUNARWING-PATCH.md ]]; then
    continue
  fi
  if [[ " ${RIGCORE_MARKER_FILES[*]} " != *" $rel "* ]]; then
    echo "refresh-vendor: WARNING $marked carries the WI#292 marker but is not in RIGCORE_MARKER_FILES; add it so a revert of it is caught." >&2
  fi
done < <(grep -rl "$RIGCORE_MARKER" "$RIGCORE_DIR")
rigcore_committed_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$RIGCORE_DIR/Cargo.toml" | head -n1)"

# --- WI#1073 reqwest patch (path patched into patches/, not vendor/) ---
# reqwest is selected through [patch.crates-io] from patches/reqwest, so cargo
# vendor vendors the PRISTINE crate as well without any consumer: a stray. That
# stray must stay, because it is the re-apply base when the pin moves. The
# patch itself (see patches/reqwest/LUNARWING-PATCH.md) is a path patch and
# needs no restore; this only asserts the two halves have not drifted apart.
REQWEST_PATCHED_DIR="$PWD/patches/reqwest"
if [[ -f "$REQWEST_PATCHED_DIR/Cargo.toml" ]]; then
  reqwest_patch_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$REQWEST_PATCHED_DIR/Cargo.toml" | head -n1)"
  reqwest_vendor_dir="$VENDOR_DIR/reqwest"
  if [[ -f "$reqwest_vendor_dir/Cargo.toml" ]]; then
    reqwest_vendor_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$reqwest_vendor_dir/Cargo.toml" | head -n1)"
    if [[ "$reqwest_patch_version" != "$reqwest_vendor_version" ]]; then
      echo "refresh-vendor: WARNING patches/reqwest ($reqwest_patch_version) and vendor/reqwest ($reqwest_vendor_version) differ." >&2
      echo "  Re-apply the WI#1073 patch (patches/reqwest/LUNARWING-PATCH.md) onto the new" >&2
      echo "  version and delete the superseded vendor dir." >&2
    fi
  else
    echo "refresh-vendor: WARNING vendor/reqwest is gone; patches/reqwest has no pristine re-apply base." >&2
  fi
fi


# An interrupted cargo vendor also leaves its .vendor-staging* temp dirs in the
# vendor dir. cargo ignores dot dirs in a directory source and never deletes
# them (--no-delete, and its own cleanup skips dot entries), but the set check
# below would report them as strays ("lockfiles drifted"). They are never
# legitimate outside a running cargo vendor, so clear them first.
for staging in "$VENDOR_DIR"/.vendor-staging*; do
  [[ -d "$staging" ]] || continue
  echo "refresh-vendor: removing $staging left behind by an interrupted cargo vendor run" >&2
  rm -rf -- "$staging"
done

# cargo vendor resolves and downloads everything first, then deletes and
# re-extracts each crate dir in turn, rig-core among them. If it fails or is
# interrupted after rewriting rig-core (set -e exit, Ctrl-C, SIGTERM, SIGHUP —
# bash runs the EXIT trap for all of them), put the committed patched tree
# back so the patch is not left wiped and a plain re-run starts clean. The
# tree was clean before cargo ran (guard above), so any change or new file
# here is cargo's. Restore before writing anything and without errexit:
# stderr may already be gone (a `| tee` reader killed by the same Ctrl-C, a
# hung-up terminal), and a failed write must not cut the restore short.
rigcore_restore_after_aborted_vendor() {
  set +e
  [[ -n "$(git status --porcelain -- "$RIGCORE_DIR" 2>/dev/null)" ]] || return 0
  if git checkout -q HEAD -- "$RIGCORE_DIR" && git clean -fdq -- "$RIGCORE_DIR"; then
    echo "refresh-vendor: cargo vendor stopped after rewriting $RIGCORE_DIR; restored the committed WI#292 patch from git." >&2
  else
    echo "refresh-vendor: ERROR cargo vendor stopped after rewriting $RIGCORE_DIR and the restore failed; from the repo root run: git checkout HEAD -- ic/$RIGCORE_DIR && git clean -fd -- ic/$RIGCORE_DIR" >&2
  fi
}

echo "refresh-vendor: cargo vendor --locked --no-delete $VENDOR_DIR ${sync_args[*]} $*" >&2
trap rigcore_restore_after_aborted_vendor EXIT
cargo vendor --locked --no-delete "$VENDOR_DIR" "${sync_args[@]}" "$@"
trap - EXIT

# --- WI#292 rig-core patch restore (post-vendor) ---
# cargo vendor just rewrote rig-core from the registry. If the version moved,
# the committed patch belongs to the old sources — refuse to restore it and
# fail loudly so the patch is re-applied onto the NEW version by hand.
rigcore_vendored_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$RIGCORE_DIR/Cargo.toml" | head -n1)"
if [[ "$rigcore_vendored_version" != "$rigcore_committed_version" ]]; then
  echo "refresh-vendor: ERROR rig-core was re-vendored at a NEW version ($rigcore_committed_version -> $rigcore_vendored_version)." >&2
  echo "  The WI#292 patch does not auto-apply across versions: re-apply it onto the new" >&2
  echo "  sources, regenerate rig-core's .cargo-checksum.json, commit, then re-run this script." >&2
  echo "  cargo vendor removed $RIGCORE_DIR/LUNARWING-PATCH.md; from the repo root read it with" >&2
  echo "  git show HEAD:ic/$RIGCORE_DIR/LUNARWING-PATCH.md (patch commits: git log -- ic/$RIGCORE_DIR/src)." >&2
  echo "  To back the bump out instead, revert it in the lockfiles, then from the repo root run:" >&2
  echo "    git checkout HEAD -- ic/$RIGCORE_DIR && git clean -fd -- ic/$RIGCORE_DIR" >&2
  exit 1
fi
# Same version: the committed tree (patched sources + matching
# .cargo-checksum.json) is the correct end state; restore it from git.
git checkout HEAD -- "$RIGCORE_DIR"
rigcore_unpatched="$(rigcore_unpatched_files)"
if [[ -n "$rigcore_unpatched" ]]; then
  echo "refresh-vendor: ERROR rig-core patch restore from git failed (marker still missing after restore):" >&2
  echo "$rigcore_unpatched" >&2
  exit 1
fi
echo "refresh-vendor: restored rig-core WI#292 patch from git (cargo vendor had overwritten it with pristine $rigcore_vendored_version sources)" >&2

# The directory source requires `.cargo-checksum.json` in every vendor/*
# subdir, including the hand-vendored libsignal path deps that cargo vendor
# never rewrites. Regenerate them if missing (checksums for all files).
for path_dep in "$VENDOR_DIR/libsignal-protocol" "$VENDOR_DIR/libsignal-protocol-sys"; do
  if [[ -d "$path_dep" && ! -f "$path_dep/.cargo-checksum.json" ]]; then
    echo "refresh-vendor: generating $path_dep/.cargo-checksum.json" >&2
    python3 - "$path_dep" <<'PYEOF'
import hashlib, json, os, sys
crate = sys.argv[1]
files = {}
for root, dirs, names in os.walk(crate):
    dirs.sort()
    for n in sorted(names):
        p = os.path.join(root, n)
        rel = os.path.relpath(p, crate).replace(os.sep, "/")
        if rel == ".cargo-checksum.json":
            continue
        with open(p, "rb") as fh:
            files[rel] = hashlib.sha256(fh.read()).hexdigest()
with open(os.path.join(crate, ".cargo-checksum.json"), "w") as fh:
    json.dump({"files": files}, fh, indent=1, sort_keys=True)
    fh.write("\n")
PYEOF
  fi
done

# Reconcile the set against the committed lockfiles (the approved pins). Cargo's
# mandatory --no-delete mode preserves superseded versions of crates still in
# use, but it also leaves crates whose names disappeared from every lockfile.
# --prune-removed removes only those wholly unused names; never re-resolve the
# locks. Local [patch.crates-io] and pre-vendored path dependencies are exempt.
PRUNE_REMOVED="$prune_removed" PRUNE_VERSIONS="${prune_versions[*]:-}" python3 - "$VENDOR_DIR" "${lockfiles[@]}" <<'PYEOF'
import os, shutil, sys, tomllib

vendor_dir = sys.argv[1]
lockfiles = sys.argv[2:]

# Every non-workspace package in a lockfile carries a `source` (registry+ or
# git+); cargo vendor vendored both families into the vendor dir. Workspace-
# local packages have no source and are never vendored.
lock_names = set()
lock_packages = set()
patched_names = set()
# WI#1073: reqwest is path-patched; vendor/reqwest is kept as the re-apply
# base, so the stray check must tolerate it. (Path patches are skipped, so the
# patched copy itself is never a vendor dir candidate.)
patched_names.add("reqwest")
for lock in lockfiles:
    with open(lock, "rb") as fh:
        for pkg in tomllib.load(fh).get("package", []):
            if pkg.get("source"):
                lock_names.add(pkg["name"])
                lock_packages.add((pkg["name"], pkg["version"]))
    # A lockfile without a sibling manifest has no [patch] table to read
    # (!1952 OV-1: the unconditional open crashed the set check).
    manifest = os.path.join(os.path.dirname(lock), "Cargo.toml")
    if not os.path.isfile(manifest):
        continue
    with open(manifest, "rb") as fh:
        manifest_data = tomllib.load(fh)
    patched_names.update(manifest_data.get("patch", {}).get("crates-io", {}))


def base_candidates(d):
    # cargo vendor uses bare crate names for the newest pinned version and
    # name-<version> dirs for collided versions of the same crate. Reverse it
    # by cutting at any dash that is followed by a version digit — this also
    # handles real names ending in digits (md-5-0.10.6 -> md-5).
    yield d
    for i, ch in enumerate(d):
        if ch == "-" and i + 1 < len(d) and d[i + 1].isdigit():
            yield d[:i]


strays, joints = [], {}
for d in sorted(os.listdir(vendor_dir)):
    if not os.path.isdir(os.path.join(vendor_dir, d)):
        continue
    if d in ("libsignal-protocol", "libsignal-protocol-sys") or d in patched_names:
        continue  # path dependencies are not registry-vendored crates
    base = next((c for c in base_candidates(d) if c in lock_names), None)
    if base is None:
        strays.append(d)
        continue
    joints[base] = joints.get(base, 0) + 1

if strays and os.environ["PRUNE_REMOVED"] == "0":
    print(
        "refresh-vendor: ERROR vendored dirs outside every synced Cargo.lock "
        + f"({len(strays)}): {strays[:10]} — lockfiles drifted (fix the locks, "
        + "do not re-resolve) or these crates left every lock (re-run with "
        + "--prune-removed after reviewing the removals)",
        file=sys.stderr,
    )
    sys.exit(1)

for d in strays:
    crate_dir = os.path.join(vendor_dir, d)
    print(f"refresh-vendor: removing {crate_dir} (absent from every synced Cargo.lock)")
    shutil.rmtree(crate_dir)

requested_prunes = sorted(set(filter(None, os.environ["PRUNE_VERSIONS"].split())))
for spec in requested_prunes:
    if spec.count("@") != 1:
        print(f"refresh-vendor: ERROR invalid --prune-version '{spec}'; expected name@version", file=sys.stderr)
        sys.exit(1)
    name, version = spec.split("@")
    if not name or not version:
        print(f"refresh-vendor: ERROR invalid --prune-version '{spec}'; expected name@version", file=sys.stderr)
        sys.exit(1)
    if (name, version) in lock_packages:
        print(f"refresh-vendor: ERROR refusing to prune locked package {spec}", file=sys.stderr)
        sys.exit(1)
    if name in ("libsignal-protocol", "libsignal-protocol-sys") or name in patched_names:
        print(f"refresh-vendor: ERROR refusing to prune path/patch dependency {spec}", file=sys.stderr)
        sys.exit(1)

    matches = []
    for d in (name, f"{name}-{version}"):
        crate_dir = os.path.join(vendor_dir, d)
        manifest = os.path.join(crate_dir, "Cargo.toml")
        if not os.path.isdir(crate_dir):
            continue
        if not os.path.isfile(manifest):
            print(f"refresh-vendor: ERROR cannot identify package in {crate_dir}", file=sys.stderr)
            sys.exit(1)
        with open(manifest, "rb") as fh:
            package = tomllib.load(fh).get("package", {})
        if (package.get("name"), package.get("version")) == (name, version):
            matches.append(crate_dir)
    if len(matches) != 1:
        print(
            f"refresh-vendor: ERROR expected one vendor directory for unlocked {spec}, found {len(matches)}",
            file=sys.stderr,
        )
        sys.exit(1)
    print(f"refresh-vendor: removing {matches[0]} (requested unlocked {spec})")
    shutil.rmtree(matches[0])
    joints[name] -= 1
    if joints[name] == 0:
        del joints[name]

top = sorted(joints.items(), key=lambda kv: -kv[1])[:5]
print(
    f"refresh-vendor: {sum(joints.values())} crate dirs, {len(joints)} unique names; "
    + ", ".join(f"{n}x{c}" for n, c in top)
)
print("refresh-vendor: vendor set matches synced Cargo.lock files")
PYEOF

# The unvendored cargo-deny wrapper (../.gitlab/scripts/cargo-deny-check.sh)
# enforces yanked = "deny" against the real crates.io index; running the check
# from inside ic/ would source-replace the registry away and silently skip it.
echo "refresh-vendor: cargo-deny advisories gate (unvendored context)" >&2
bash ../.gitlab/scripts/cargo-deny-check.sh
echo "refresh-vendor: OK - review the $VENDOR_DIR/ diff, then commit" >&2
echo "refresh-vendor: next refresh the secret-history baseline with .gitlab/scripts/refresh-secret-history-baseline.py (see .gitlab/README.md)" >&2
