#!/usr/bin/env bash
# Regenerate the committed crates.io vendor dir (ic/vendor/), assert the
# result still matches the committed lockfiles set-wise, and re-verify the
# vendored set against the RustSec advisory database before merge.
#
# Usage: scripts/refresh-vendor.sh [--prune-removed] [extra cargo-vendor args...]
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
#   - The post-vendor set check compares vendor/ against the committed Cargo.lock
#     files (the approved pins), never re-resolving them. By default any stray
#     fails the check. --prune-removed explicitly removes crate names absent
#     from every lock; superseded versions of locked crates always remain.
set -euo pipefail

prune_removed=0
if [[ "${1:-}" == "--prune-removed" ]]; then
  prune_removed=1
  shift
fi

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

echo "refresh-vendor: cargo vendor --locked --no-delete $VENDOR_DIR ${sync_args[*]} $*" >&2
cargo vendor --locked --no-delete "$VENDOR_DIR" "${sync_args[@]}" "$@"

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
PRUNE_REMOVED="$prune_removed" python3 - "$VENDOR_DIR" "${lockfiles[@]}" <<'PYEOF'
import os, shutil, sys, tomllib

vendor_dir = sys.argv[1]
lockfiles = sys.argv[2:]

# Every non-workspace package in a lockfile carries a `source` (registry+ or
# git+); cargo vendor vendored both families into the vendor dir. Workspace-
# local packages have no source and are never vendored.
lock_names = set()
patched_names = set()
for lock in lockfiles:
    with open(lock, "rb") as fh:
        for pkg in tomllib.load(fh).get("package", []):
            if pkg.get("source"):
                lock_names.add(pkg["name"])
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
