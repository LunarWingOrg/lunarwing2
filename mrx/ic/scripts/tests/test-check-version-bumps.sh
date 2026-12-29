#!/usr/bin/env bash
set -euo pipefail

repo_root=$(git rev-parse --show-toplevel)
fixture_root=$(mktemp -d)
trap 'rm -rf "$fixture_root"' EXIT

mkdir -p \
    "$fixture_root/.gitlab/scripts" \
    "$fixture_root/ic/scripts" \
    "$fixture_root/ic/tools-src/demo" \
    "$fixture_root/ic/channels-src" \
    "$fixture_root/ic/registry/tools" \
    "$fixture_root/ic/registry/channels" \
    "$fixture_root/ic/wit" \
    "$fixture_root/ic/src/tools/wasm" \
    "$fixture_root/linked-tool/src" \
    "$fixture_root/linked-channel/src" \
    "$fixture_root/linked-sibling/src"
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
printf 'package lunarwing:channel@0.3.0;\n' > "$fixture_root/ic/wit/channel.wit"
printf 'pub const WIT_TOOL_VERSION: &str = "0.3.0";\npub const WIT_CHANNEL_VERSION: &str = "0.3.0";\n' \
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

# --- WI#1195: linked (symlinked) source trees --------------------------------
#
# The registry's weechat/darkirc/gotify entries point at `ic/` paths that are
# directory symlinks out of the project prefix. Git reports their changes
# under the repository target, which the prefix-scoped diff never sees. The
# fixture mirrors that shape: `ic/tools-src/linked` and `ic/channels-src/linked`
# are symlinks to sibling directories outside `ic/`, plus a same-named
# sibling that must NOT be selected.

# The agreement loop above is state-sensitive; start the linked section from
# a green baseline (the WIT-incompatible pin from the previous case included).
sed -i 's/"wit_version": "0.5.0"/"wit_version": "0.4.1"/' \
    "$fixture_root/ic/registry/tools/demo-tool.json" \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" commit -qam "restore demo WIT agreement"

ln -s ../../linked-tool "$fixture_root/ic/tools-src/linked"
ln -s ../../linked-channel "$fixture_root/ic/channels-src/linked"

printf 'linked tool source\n' > "$fixture_root/linked-tool/linked-tool.txt"
printf 'linked channel source\n' > "$fixture_root/linked-channel/linked-channel.txt"
printf 'sibling source\n' > "$fixture_root/linked-sibling/linked-sibling.txt"
printf '{ "name": "linked-tool", "version": "0.2.0", "wit_version": "0.4.1",\n  "source": { "dir": "tools-src/linked", "capabilities": "linked-tool.capabilities.json" } }\n' \
    > "$fixture_root/ic/registry/tools/linked-tool.json"
printf '{ "name": "linked-tool", "version": "0.2.0", "wit_version": "0.4.1" }\n' \
    > "$fixture_root/linked-tool/linked-tool.capabilities.json"
printf '{ "name": "linked-channel", "version": "0.1.5", "wit_version": "0.4.1",\n  "source": { "dir": "channels-src/linked", "capabilities": "linked-channel.capabilities.json" } }\n' \
    > "$fixture_root/ic/registry/channels/linked-channel.json"
printf '{ "name": "linked-channel", "version": "0.1.5", "wit_version": "0.4.1" }\n' \
    > "$fixture_root/linked-channel/linked-channel.capabilities.json"

git -C "$fixture_root" add -- ic/tools-src/linked ic/channels-src/linked \
    linked-tool linked-channel linked-sibling \
    ic/registry/tools/linked-tool.json ic/registry/channels/linked-channel.json
git -C "$fixture_root" commit -qm "add linked tool and channel lanes"

# Green: no changed files at all.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "No changed files detected" <<< "$output"

# Red: a source-only change in the linked TOOL tree demands a newer pin.
printf 'linked tool change\n' >> "$fixture_root/linked-tool/linked-tool.txt"
git -C "$fixture_root" commit -qam "change linked tool source"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a linked-tool source change without a bump to fail" >&2
    exit 1
fi
grep -Fq "tools-src/linked/ changed" <<< "$output"
grep -Fq "registry/tools/linked-tool.json version was not bumped" <<< "$output"
if grep -Fq "channels-src/linked/ changed" <<< "$output"; then
    echo "unrelated linked channel must not be selected by a tool-only delta" >&2
    exit 1
fi

# Green: the matching, strictly newer pin pair passes through the real CI
# wrapper against the failing delta's base.
base_sha=$(git -C "$fixture_root" rev-parse HEAD~1)
sed -i 's/"version": "0.2.0"/"version": "0.2.1"/' \
    "$fixture_root/ic/registry/tools/linked-tool.json" \
    "$fixture_root/linked-tool/linked-tool.capabilities.json"
git -C "$fixture_root" commit -qam "bump linked tool release"
before_sha=$(git -C "$fixture_root" rev-parse HEAD)
output=$(
    cd "$fixture_root"
    CI_MERGE_REQUEST_TARGET_BRANCH_NAME=master \
    CI_MERGE_REQUEST_DIFF_BASE_SHA="$base_sha" \
    CI_COMMIT_BEFORE_SHA="$before_sha" \
    CI_MERGE_REQUEST_LABELS="" \
        bash .gitlab/scripts/version-policy.sh
)
grep -Fq "Registry version: 0.2.0 -> 0.2.1" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "Registry version: 0.2.0 -> 0.2.1" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"

# Red: the linked CHANNEL tree needs its own selection.
printf 'linked channel change\n' >> "$fixture_root/linked-channel/linked-channel.txt"
git -C "$fixture_root" commit -qam "change linked channel source"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a linked-channel source change without a bump to fail" >&2
    exit 1
fi
grep -Fq "channels-src/linked/ changed" <<< "$output"
grep -Fq "registry/channels/linked-channel.json version was not bumped" <<< "$output"

# Red: a mixed diff reports EVERY affected linked extension, and an ordinary
# in-tree directory must be selected in the same report.
printf 'mixed change\n' >> "$fixture_root/linked-tool/linked-tool.txt"
printf 'mixed change\n' >> "$fixture_root/linked-channel/linked-channel.txt"
printf 'mixed in-tree change\n' >> "$fixture_root/ic/tools-src/demo/source.txt"
git -C "$fixture_root" commit -qam "change both linked trees and an in-tree dir"
mixed_base=$(git -C "$fixture_root" rev-parse HEAD~1)
if output=$(BASE_SHA="$mixed_base" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a mixed linked diff without bumps to fail" >&2
    exit 1
fi
grep -Fq "tools-src/linked/ changed" <<< "$output"
grep -Fq "channels-src/linked/ changed" <<< "$output"
grep -Fq "tools-src/demo/ changed" <<< "$output"

# Green: bumping every affected pin closes the mixed diff.
sed -i 's/"version": "0.1.5"/"version": "0.1.6"/' \
    "$fixture_root/ic/registry/channels/linked-channel.json" \
    "$fixture_root/linked-channel/linked-channel.capabilities.json"
sed -i 's/"version": "0.2.1"/"version": "0.2.2"/' \
    "$fixture_root/ic/registry/tools/linked-tool.json" \
    "$fixture_root/linked-tool/linked-tool.capabilities.json"
sed -i 's/"version": "1.0.4"/"version": "1.0.5"/' \
    "$fixture_root/ic/registry/tools/demo-tool.json" \
    "$fixture_root/ic/tools-src/demo/demo-tool.capabilities.json"
git -C "$fixture_root" commit -qam "bump every affected release"
output=$(BASE_SHA="$mixed_base" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "Registry version: 0.2.1 -> 0.2.2" <<< "$output"
grep -Fq "Registry version: 0.1.5 -> 0.1.6" <<< "$output"
grep -Fq "Registry version: 1.0.4 -> 1.0.5" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"

# Red: changing only the registry pin still fails for a linked tree — the
# selection comes from the changed source, not the manifest.
printf 'pin-only edit\n' >> "$fixture_root/linked-tool/linked-tool.txt"
git -C "$fixture_root" commit -qam "touch linked tool source"
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "0.2.2"/"version": "0.2.3"/' \
    "$fixture_root/ic/registry/tools/linked-tool.json"
git -C "$fixture_root" commit -qam "registry pin without sidecar alignment"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a pin-only bump with a lagging sidecar to fail" >&2
    exit 1
fi
grep -Fq "declares '0.2.2'" <<< "$output"

# Aligning the sidecar now IS metadata alignment and must pass for the
# linked tree, reading the base sidecar through the repository path.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
sed -i 's/"version": "0.2.2"/"version": "0.2.3"/' \
    "$fixture_root/linked-tool/linked-tool.capabilities.json"
git -C "$fixture_root" commit -qam "align linked sidecar to pin"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "only the capabilities metadata was aligned to it" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"

# A similarly named sibling outside the registered tree must not trigger a
# bump, and repointing the link must not silently lose coverage.
printf 'sibling change\n' >> "$fixture_root/linked-sibling/linked-sibling.txt"
git -C "$fixture_root" commit -qam "change an unregistered sibling"
base_sha=$(git -C "$fixture_root" rev-parse HEAD~1)
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "No changed files detected" <<< "$output"

# Repoint the link at the sibling tree: the symlink blob itself changes and
# the old target's tracked files leave the diff, so the change must still
# select the registered extension and demand its bump instead of passing
# silently.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
printf '{ "name": "linked-tool", "version": "0.2.3", "wit_version": "0.4.1" }\n' \
    > "$fixture_root/linked-sibling/linked-tool.capabilities.json"
rm "$fixture_root/ic/tools-src/linked"
ln -s ../../linked-sibling "$fixture_root/ic/tools-src/linked"
git -C "$fixture_root" add -- ic/tools-src/linked linked-sibling
git -C "$fixture_root" commit -qm "repoint the linked tool at another tree"
if output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh" 2>&1); then
    echo "expected a repointed linked lane without a bump to fail" >&2
    exit 1
fi
grep -Fq "tools-src/linked/ changed" <<< "$output"
grep -Fq "registry/tools/linked-tool.json version was not bumped" <<< "$output"

# Bumping the pair closes the repointed lane.
sed -i 's/"version": "0.2.3"/"version": "0.2.4"/' \
    "$fixture_root/ic/registry/tools/linked-tool.json" \
    "$fixture_root/linked-sibling/linked-tool.capabilities.json"
git -C "$fixture_root" commit -qam "bump for the repointed lane"
output=$(BASE_SHA="$base_sha" bash "$fixture_root/ic/scripts/check-version-bumps.sh")
grep -Fq "Registry version: 0.2.3 -> 0.2.4" <<< "$output"
grep -Fq "All version checks passed." <<< "$output"

# A switch back plus alignment is still a switch to different code.
sed -i 's/"version": "0.2.3"/"version": "0.2.4"/' \
    "$fixture_root/linked-tool/linked-tool.capabilities.json"
rm "$fixture_root/ic/tools-src/linked"
ln -s ../../linked-tool "$fixture_root/ic/tools-src/linked"
git -C "$fixture_root" add -- ic/tools-src/linked linked-tool
git -C "$fixture_root" commit -qm "restore the linked tool target"
base_sha=$(git -C "$fixture_root" rev-parse HEAD~1)
expect_rejection() {
    if output=$(run_mr_policy 2>&1); then
        echo "expected version-policy to reject: $1" >&2
        exit 1
    fi
    grep -Fq "$1" <<< "$output"
}
expect_rejection "registry/tools/linked-tool.json version was not bumped"
sed -i 's/"version": "0.2.4"/"version": "0.2.5"/' \
    "$fixture_root/ic/registry/tools/linked-tool.json" \
    "$fixture_root/linked-tool/linked-tool.capabilities.json"
git -C "$fixture_root" commit -qam "bump for switch back"
output=$(run_mr_policy)
grep -Fq "All version checks passed." <<< "$output"

# Git usually reports this as one rename. Both packages changed.
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
git -C "$fixture_root" mv linked-tool/linked-tool.txt linked-channel/moved.txt
git -C "$fixture_root" commit -qm "move between registered trees"
expect_rejection "registry/tools/linked-tool.json version was not bumped"
grep -Fq "registry/channels/linked-channel.json version was not bumped" <<< "$output"

base_sha=$(git -C "$fixture_root" rev-parse HEAD)
printf 'unicode\n' > "$fixture_root/linked-tool/src/café.rs"
printf 'newline\n' > "$fixture_root/linked-channel/src/"$'two\nlines.rs'
git -C "$fixture_root" add linked-tool linked-channel
git -C "$fixture_root" commit -qm "add paths Git quotes"
expect_rejection "registry/tools/linked-tool.json version was not bumped"
grep -Fq "registry/channels/linked-channel.json version was not bumped" <<< "$output"

# Neither indirection nor an untracked or external source may supply a pin.
ln -s linked-tool "$fixture_root/redirect"
ln -sfn ../../redirect "$fixture_root/ic/tools-src/linked"
git -C "$fixture_root" add redirect ic/tools-src/linked
git -C "$fixture_root" commit -qm "add intermediate link"
base_sha=$(git -C "$fixture_root" rev-parse HEAD)
expect_rejection "requires a direct, tracked source"
mkdir "$fixture_root/untracked"
cp "$fixture_root/linked-tool/linked-tool.capabilities.json" "$fixture_root/untracked/"
ln -sfn ../../untracked "$fixture_root/ic/tools-src/linked"
git -C "$fixture_root" commit -qam "redirect outside tracked tree"
expect_rejection "requires a direct, tracked source"
ln -sfn ../../.. "$fixture_root/ic/tools-src/linked"
git -C "$fixture_root" commit -qam "escape repository"
expect_rejection "requires a direct, tracked source"

echo "check-version-bumps tests passed"
