#!/usr/bin/env bash
set -euo pipefail

repo_root=$(git rev-parse --show-toplevel)
fixture_root=$(mktemp -d)
trap 'rm -rf "$fixture_root"' EXIT

mkdir -p \
    "$fixture_root/.gitlab/scripts" \
    "$fixture_root/ic/scripts" \
    "$fixture_root/ic/tools-src/demo" \
    "$fixture_root/ic/registry/tools" \
    "$fixture_root/ic/wit" \
    "$fixture_root/ic/src/tools/wasm"
cp "$repo_root/ic/scripts/check-version-bumps.sh" "$fixture_root/ic/scripts/"
cp "$repo_root/.gitlab/scripts/version-policy.sh" "$fixture_root/.gitlab/scripts/"

git -C "$fixture_root" init -q
git -C "$fixture_root" config user.email "ci@example.invalid"
git -C "$fixture_root" config user.name "CI Test"

printf 'base\n' > "$fixture_root/ic/tools-src/demo/source.txt"
cat > "$fixture_root/ic/tools-src/demo/Cargo.toml" <<'TOML'
[package]
name = "demo-tool"
version = "1.0.0"
TOML
cat > "$fixture_root/ic/registry/tools/demo-tool.json" <<'JSON'
{
  "name": "demo-tool",
  "version": "1.0.0",
  "wit_version": "0.3.0",
  "source": {
    "dir": "tools-src/demo",
    "capabilities": "demo-tool.capabilities.json"
  }
}
JSON
cat > "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json" <<'JSON'
{
  "name": "demo-tool",
  "version": "1.0.0",
  "wit_version": "0.3.0"
}
JSON
printf 'package lunarwing:agent@0.3.0;\n' > "$fixture_root/ic/wit/tool.wit"
printf 'pub const WIT_TOOL_VERSION: &str = "0.3.0";\n' \
    > "$fixture_root/ic/src/tools/wasm/mod.rs"
git -C "$fixture_root" add .
git -C "$fixture_root" commit -qm "base"
base_sha=$(git -C "$fixture_root" rev-parse HEAD)

printf 'changed\n' > "$fixture_root/ic/tools-src/demo/source.txt"
cat > "$fixture_root/ic/registry/tools/demo-tool.json" <<'JSON'
{
  "name": "demo-tool",
  "version": "1.0.1",
  "wit_version": "0.3.0",
  "source": {
    "dir": "tools-src/demo",
    "capabilities": "demo-tool.capabilities.json"
  }
}
JSON
sed -i 's/"version": "1.0.0"/"version": "1.0.1"/' "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add .
git -C "$fixture_root" commit -qm "bump extension"

output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "Registry version: 1.0.0 -> 1.0.1" <<< "$output"

base_sha=$(git -C "$fixture_root" rev-parse HEAD)
printf 'changed again\n' > "$fixture_root/ic/tools-src/demo/source.txt"
git -C "$fixture_root" add .
git -C "$fixture_root" commit -qm "miss version bump"

if BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" > "$fixture_root/failure.log" 2>&1; then
    echo "expected unchanged registry version to fail" >&2
    exit 1
fi
grep -Fq "registry/tools/demo-tool.json version was not bumped" "$fixture_root/failure.log"

# A metadata-only alignment to an already-shipped registry release must fail
# through the exact CI wrapper, even when all current version fields agree.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/version = "1.0.0"/version = "1.0.1"/' "$fixture_root/ic/tools-src/demo/Cargo.toml"
git -C "$fixture_root" add -- ic/tools-src/demo/Cargo.toml
git -C "$fixture_root" commit -qm "align metadata without registry bump"
before_sha=$(git -C "$fixture_root" rev-parse HEAD)
run_mr_policy() {
    (
        cd "$fixture_root"
        CI_MERGE_REQUEST_TARGET_BRANCH_NAME=aragents/kimil00p/v2.1.4.0 \
        CI_MERGE_REQUEST_DIFF_BASE_SHA="$base_sha" \
        CI_COMMIT_BEFORE_SHA="$before_sha" \
        CI_MERGE_REQUEST_LABELS="" \
            bash .gitlab/scripts/version-policy.sh
    )
}
if run_mr_policy > "$fixture_root/metadata-failure.log" 2>&1; then
    echo "expected metadata-only alignment without a registry bump to fail" >&2
    exit 1
fi
grep -Fq "Base commit: $base_sha" "$fixture_root/metadata-failure.log"
grep -Fq "Registry version: 1.0.1 -> 1.0.1" "$fixture_root/metadata-failure.log"
grep -Fq "registry/tools/demo-tool.json version was not bumped" "$fixture_root/metadata-failure.log"

sed -i 's/"version": "1.0.1"/"version": "1.0.2"/' "$fixture_root/ic/registry/tools/demo-tool.json"
sed -i 's/version = "1.0.1"/version = "1.0.2"/' "$fixture_root/ic/tools-src/demo/Cargo.toml"
sed -i 's/"version": "1.0.1"/"version": "1.0.2"/' "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add -- ic/registry/tools/demo-tool.json ic/tools-src/demo/Cargo.toml ic/tools-src/demo/demo-tool.capabilities.json
git -C "$fixture_root" commit -qm "advance corrected extension release"
before_sha=$(git -C "$fixture_root" rev-parse HEAD)
output=$(run_mr_policy)
grep -Fq "Base commit: $base_sha" <<< "$output"
grep -Fq "Registry version: 1.0.1 -> 1.0.2" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"

# A capabilities sidecar that lags its registry pin breaks build identity even
# with no other source change: install copies the sidecar verbatim.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "1.0.2"/"version": "0.9.0"/' "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add -- ic/tools-src/demo/demo-tool.capabilities.json
git -C "$fixture_root" commit -qm "drift capabilities version"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected capabilities drift to fail" >&2
    exit 1
fi
grep -Fq "pins '1.0.2' but tools-src/demo/demo-tool.capabilities.json declares '0.9.0'" <<< "$output"

# Aligning the sidecar to the unchanged pin is the fix for that drift and must
# pass without demanding yet another registry bump.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "0.9.0"/"version": "1.0.2"/' "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add -- ic/tools-src/demo/demo-tool.capabilities.json
git -C "$fixture_root" commit -qm "align capabilities to registry pin"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "only the capabilities metadata was aligned to it" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"

# The alignment exemption must not cover a real source change.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
printf 'changed with caps alignment\n' > "$fixture_root/ic/tools-src/demo/source.txt"
sed -i 's/"version": "1.0.2"/"version": "1.0.1"/' "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add -- ic/tools-src/demo
git -C "$fixture_root" commit -qm "change source with capabilities alignment"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a source change with a capabilities alignment to fail" >&2
    exit 1
fi
grep -Fq "registry/tools/demo-tool.json version was not bumped" <<< "$output"

# A drift-only state with nothing changed under the project prefix must still
# fail. The agreement loop runs unconditionally, so it can record ERRORS even
# when CHANGED_FILES is empty, and the early exit used to return 0 straight
# past a red ERROR line. A root-level source dir is the realistic trigger:
# CHANGED_FILES is scoped to -- ic, so a caps-only commit to such a lane is
# invisible to it.
mkdir -p "$fixture_root/outside-lane/outside" "$fixture_root/ic/registry/channels"
cat > "$fixture_root/ic/registry/channels/outside.json" <<'JSON'
{
  "name": "outside",
  "version": "0.1.20",
  "source": {
    "dir": "../outside-lane/outside",
    "capabilities": "outside.capabilities.json"
  }
}
JSON
printf '{ "name": "outside", "version": "0.1.0" }\n' \
    > "$fixture_root/outside-lane/outside/outside.capabilities.json"
git -C "$fixture_root" add -- ic/registry/channels/outside.json outside-lane
git -C "$fixture_root" commit -qm "add a root-level lane whose sidecar lags its pin"
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected drift with an empty CHANGED_FILES to fail" >&2
    exit 1
fi
grep -Fq "No changed files detected" <<< "$output"
grep -Fq "pins '0.1.20' but ../outside-lane/outside/outside.capabilities.json declares '0.1.0'" <<< "$output"
grep -Fq "version check(s) did not pass" <<< "$output"

# The exemption case above left the demo sidecar at 1.0.1; restore it to its
# pin so the WIT cases start from a clean agreement.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "1.0.1"/"version": "1.0.2"/' \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add -- ic/tools-src/demo/demo-tool.capabilities.json
git -C "$fixture_root" commit -qm "restore demo sidecar to its pin"

# Align the root-level lane to its pin too. A caps-only alignment outside the
# project prefix changes nothing in CHANGED_FILES and must exit 0.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "0.1.0"/"version": "0.1.20"/' \
    "$fixture_root/outside-lane/outside/outside.capabilities.json"
git -C "$fixture_root" add -- outside-lane
git -C "$fixture_root" commit -qm "align outside sidecar to its pin"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "No changed files detected" <<< "$output"

# The registry's wit_version pin must agree with the sidecar, not just the
# release version: the runtime checks the sidecar copy and hard-fails on a
# 0.x minor mismatch.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"wit_version": "0.3.0"/"wit_version": "0.4.0"/' \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add -- ic/tools-src/demo/demo-tool.capabilities.json
git -C "$fixture_root" commit -qm "drift sidecar wit_version"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected wit_version drift to fail" >&2
    exit 1
fi
grep -Fq "declares WIT '0.3.0' but tools-src/demo/demo-tool.capabilities.json declares '0.4.0'" <<< "$output"

# Restore agreement before the WIT-bump cases.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"wit_version": "0.4.0"/"wit_version": "0.3.0"/' \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add -- ic/tools-src/demo/demo-tool.capabilities.json
git -C "$fixture_root" commit -qm "restore sidecar wit_version"

# A 0.x WIT minor bump makes every shipped guest declaring the old minor
# unloadable. A green pipeline that leaves them behind is the loud-brick swap
# this item exists to close, so the bump must fail.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/@0.3.0/@0.4.0/' "$fixture_root/ic/wit/tool.wit"
sed -i 's/"0.3.0"/"0.4.0"/' "$fixture_root/ic/src/tools/wasm/mod.rs"
git -C "$fixture_root" add -- ic/wit/tool.wit ic/src/tools/wasm/mod.rs
git -C "$fixture_root" commit -qm "bump WIT to 0.4.0 without rebuilding guests"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a WIT bump with stale sidecars to fail" >&2
    exit 1
fi
grep -Fq "tools-src/demo/demo-tool.capabilities.json declares WIT '0.3.0' but the host supports '0.4.0'" <<< "$output"

# Rebuilding the guest in the same change makes the bump loadable again.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "1.0.2"/"version": "1.0.3"/' \
    "$fixture_root/ic/registry/tools/demo-tool.json" \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
sed -i 's/"wit_version": "0.3.0"/"wit_version": "0.4.0"/' \
    "$fixture_root/ic/registry/tools/demo-tool.json" \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add -- ic/registry/tools/demo-tool.json ic/tools-src/demo/demo-tool.capabilities.json
git -C "$fixture_root" commit -qm "rebuild demo tool against WIT 0.4.0"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "All version checks passed." <<< "$output"

# A patch-level WIT bump stays loadable for a 0.x guest on the same minor, so
# it must not demand a rebuild.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/@0.4.0/@0.4.1/' "$fixture_root/ic/wit/tool.wit"
sed -i 's/"0.4.0"/"0.4.1"/' "$fixture_root/ic/src/tools/wasm/mod.rs"
git -C "$fixture_root" add -- ic/wit/tool.wit ic/src/tools/wasm/mod.rs
git -C "$fixture_root" commit -qm "patch-bump the WIT"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "All version checks passed." <<< "$output"

# A release bump that moves the registry's WIT pin while the rebuilt sidecar
# still declares the old one is the same silent drift, caught by agreement.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "1.0.3"/"version": "1.0.4"/' \
    "$fixture_root/ic/registry/tools/demo-tool.json" \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
sed -i 's/"wit_version": "0.4.0"/"wit_version": "0.4.1"/' \
    "$fixture_root/ic/registry/tools/demo-tool.json"
git -C "$fixture_root" add -- ic/registry/tools/demo-tool.json ic/tools-src/demo/demo-tool.capabilities.json
git -C "$fixture_root" commit -qm "release bump with lagging sidecar WIT"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a release bump with sidecar WIT drift to fail" >&2
    exit 1
fi
grep -Fq "declares WIT '0.4.1' but tools-src/demo/demo-tool.capabilities.json declares '0.4.0'" <<< "$output"

# Aligning the sidecar WIT to the unchanged pin is metadata alignment and
# must pass without a further release bump.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"wit_version": "0.4.0"/"wit_version": "0.4.1"/' \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" add -- ic/tools-src/demo/demo-tool.capabilities.json
git -C "$fixture_root" commit -qm "align sidecar WIT to the registry pin"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "only the capabilities metadata was aligned to it" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"

# A lane directory may be a tracked symlink (mode 120000) into a root-level
# sibling tree; darkirc, weechat and gotify are. A change inside the target is
# outside the project prefix, so the project-scoped diff cannot see it. It
# must still be attributed to the lane and demand a registry bump, and the
# base-side sidecar read must follow the link (WI#1077 AVW-1).
mkdir -p "$fixture_root/linked-lane/src"
cat > "$fixture_root/ic/registry/tools/linked-tool.json" <<'JSON'
{
  "name": "linked-tool",
  "version": "2.0.0",
  "wit_version": "0.4.1",
  "source": {
    "dir": "tools-src/linked",
    "capabilities": "linked-tool.capabilities.json"
  }
}
JSON
cat > "$fixture_root/linked-lane/linked-tool.capabilities.json" <<'JSON'
{
  "name": "linked-tool",
  "version": "1.9.0",
  "wit_version": "0.4.1"
}
JSON
printf 'base\n' > "$fixture_root/linked-lane/src/lib.rs"
ln -s ../../linked-lane "$fixture_root/ic/tools-src/linked"
git -C "$fixture_root" add -- ic/registry/tools/linked-tool.json ic/tools-src/linked linked-lane
git -C "$fixture_root" commit -qm "add a symlinked lane behind its pin"
base_sha=$(git -C "$fixture_root" rev-parse HEAD)

# Aligning the sidecar through the symlink is metadata-only: the base-side
# read must follow the link, and no registry bump is demanded.
sed -i 's/"version": "1.9.0"/"version": "2.0.0"/' \
    "$fixture_root/linked-lane/linked-tool.capabilities.json"
git -C "$fixture_root" add -- linked-lane
git -C "$fixture_root" commit -qm "align the symlinked sidecar to its pin"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "only the capabilities metadata was aligned to it" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"

# A real source change inside the target must fail without a bump.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
printf 'changed\n' > "$fixture_root/linked-lane/src/lib.rs"
git -C "$fixture_root" add -- linked-lane
git -C "$fixture_root" commit -qm "change the symlinked lane without a bump"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a symlinked lane change without a registry bump to fail" >&2
    exit 1
fi
grep -Fq "registry/tools/linked-tool.json version was not bumped" <<< "$output"

# Bumping the pin with the change passes.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "2.0.0"/"version": "2.0.1"/' \
    "$fixture_root/ic/registry/tools/linked-tool.json" \
    "$fixture_root/linked-lane/linked-tool.capabilities.json"
git -C "$fixture_root" add -- ic/registry/tools/linked-tool.json linked-lane
git -C "$fixture_root" commit -qm "bump the symlinked lane pin"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "Registry version: 2.0.0 -> 2.0.1" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"

# Retargeting the lane to an existing tracked tree is itself a source change.
cp -R "$fixture_root/linked-lane" "$fixture_root/alternate-lane"
printf 'different source\n' > "$fixture_root/alternate-lane/src/lib.rs"
git -C "$fixture_root" add -- alternate-lane
git -C "$fixture_root" commit -qm "add a second source tree"
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
ln -sfn ../../alternate-lane "$fixture_root/ic/tools-src/linked"
git -C "$fixture_root" add -- ic/tools-src/linked
git -C "$fixture_root" commit -qm "retarget linked lane"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a retargeted lane without a registry bump to fail" >&2
    exit 1
fi
grep -Fq "registry/tools/linked-tool.json version was not bumped" <<< "$output"
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "2.0.1"/"version": "2.0.2"/' \
    "$fixture_root/ic/registry/tools/linked-tool.json" \
    "$fixture_root/alternate-lane/linked-tool.capabilities.json"
git -C "$fixture_root" add -- ic/registry/tools/linked-tool.json alternate-lane
git -C "$fixture_root" commit -qm "bump the retargeted lane pin"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "All version checks passed." <<< "$output"

# Registry and sidecar agreement cannot authorize an incompatible pin.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"wit_version": "0.4.1"/"wit_version": "0.5.0"/' \
    "$fixture_root/ic/registry/tools/demo-tool.json" \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" commit -qam "align both declarations to incompatible WIT"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected incompatible agreed WIT to fail with unchanged host" >&2
    exit 1
fi
grep -Fq "declares WIT '0.5.0' but the host supports '0.4.1'" <<< "$output"

echo "check-version-bumps tests passed"
