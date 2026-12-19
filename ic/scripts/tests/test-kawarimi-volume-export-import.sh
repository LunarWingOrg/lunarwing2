#!/usr/bin/env bash
#
# test-kawarimi-volume-export-import.sh — WI#312 selective volume migration.
#
# Acceptance shape (close-out review): two disposable volumes with distinct
# markers; include one and exclude the other. After a fresh import, verify the
# included file and its ownership, confirm the excluded marker NEVER entered the
# archive, load a restored skill with its sidecar, and check that a default
# export with no volume selected carries nothing.
#
# This drives the real export-tenant.sh and import-tenant.sh end to end against
# fixture tenants: it asserts on the sealed bundle's contents and on the
# restored target tree, not on dry-run text.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
IC_DIR="$(cd -- "$SCRIPT_DIR/../.." && pwd)"
EXPORT_SRC="$IC_DIR/scripts/export-tenant.sh"
IMPORT_SRC="$IC_DIR/scripts/import-tenant.sh"
VOLUMES_SRC="$IC_DIR/scripts/kawarimi-volumes.sh"

# Stage under HOME: import-tenant.sh rejects group/world-writable stage
# ancestors, and CI build-dir ancestors are.
TEST_ROOT="${HOME:?HOME must identify a secure test-stage ancestor}"
tmp="$(mktemp -d "$TEST_ROOT/kawarimi-volumes.XXXXXX")"
export KAWARIMI_IMPORT_STAGE_ROOT="$tmp/import-stage"
trap 'rm -rf "$tmp"' EXIT

failures=0
pass() { printf '  PASS: %s\n' "$1"; }
fail() { printf '  FAIL: %s\n' "$1"; failures=$((failures + 1)); }

assert_contains() {
  local label="$1" haystack="$2" needle="$3"
  if [[ "$haystack" == *"$needle"* ]]; then pass "$label"
  else fail "$label"; printf '        missing: %s\n' "$needle"; fi
}

assert_not_contains() {
  local label="$1" haystack="$2" needle="$3"
  if [[ "$haystack" != *"$needle"* ]]; then pass "$label"
  else fail "$label"; printf '        unexpectedly contains: %s\n' "$needle"; fi
}

assert_file_exists() {
  local label="$1" path="$2"
  if [[ -f "$path" ]]; then pass "$label"
  else fail "$label"; printf '        missing file: %s\n' "$path"; fi
}

assert_file_absent() {
  local label="$1" path="$2"
  if [[ ! -e "$path" ]]; then pass "$label"
  else fail "$label"; printf '        file should not exist: %s\n' "$path"; fi
}

assert_equals() {
  local label="$1" actual="$2" expected="$3"
  if [[ "$actual" == "$expected" ]]; then pass "$label"
  else fail "$label"; printf '        expected %s, got %s\n' "$expected" "$actual"; fi
}

for src in "$EXPORT_SRC" "$IMPORT_SRC" "$VOLUMES_SRC"; do
  [[ -f "$src" ]] || { printf 'missing source: %s\n' "$src" >&2; exit 2; }
done

# ---------------------------------------------------------------------------
# Shared fixtures: two fake container runtimes' worth of shims for BOTH sides.
# ---------------------------------------------------------------------------
fixture_uid="$(id -u)"
fixture_gid="$(id -g)"

# The tenant home both sides resolve through getent. Export reads the source
# tree; import writes the target tree into a DIFFERENT home so a restore cannot
# accidentally pass by reading the source.
SRC_HOME="$tmp/src-home/alpha"
DST_HOME="$tmp/dst-home/alpha"

make_source_tree() {
  local root="$SRC_HOME/lunarwing"
  mkdir -p "$root/env" "$root/state/xmpp" \
    "$root/opencode-workspace" "$root/kimi-workspace" \
    "$root/state/skills/demo-skill" "$root/state/installed_skills"
  chmod 0700 "$SRC_HOME" "$root" "$root/env" "$root/state"
  cat >"$root/env/lunarwing.env" <<ENV
DATABASE_BACKEND=postgres
DATABASE_URL=postgres://lunarwing:test@127.0.0.1:5432/lunarwing
SECRETS_MASTER_KEY=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
XMPP_JID=alpha@example.test
XMPP_PASSWORD=fake-xmpp-password
ENV
  chmod 0600 "$root/env/lunarwing.env"
  printf 'XMPP_JID=alpha@example.test\nXMPP_PASSWORD=fake-xmpp-password\n' \
    >"$root/env/xmpp-bridge.env"
  chmod 0600 "$root/env/xmpp-bridge.env"

  # INCLUDED volume: opencode-workspace carries a marker plus a nested tree.
  printf 'INCLUDED-VOLUME-MARKER\n' >"$root/opencode-workspace/keep-me.txt"
  ln "$root/opencode-workspace/keep-me.txt" "$root/opencode-workspace/second.txt"
  mkdir -p "$root/opencode-workspace/nested/deep"
  printf 'nested payload\n' >"$root/opencode-workspace/nested/deep/file.txt"

  # EXCLUDED volume: kimi-workspace carries a marker that must never be archived.
  printf 'EXCLUDED-VOLUME-MARKER\n' >"$root/kimi-workspace/leave-me-behind.txt"

  # A skill with its sidecar, for the "loads a restored skill with its sidecar"
  # half of the acceptance.
  cat >"$root/state/skills/demo-skill/SKILL.md" <<'SKILL'
---
name: demo-skill
description: A disposable skill used to prove sidecar restore.
---
Demo skill body.
SKILL
  printf 'sidecar payload\n' >"$root/state/skills/demo-skill/reference.md"
  printf 'installed marker\n' >"$root/state/installed_skills/installed.txt"

  # State the generic archive already carries (must stay untouched by WI#312).
  printf 'OMEMO fixture\n' >"$root/state/xmpp/omemo-store.json"
}

make_target_tree() {
  # The destination is a FRESH tenant: add-tenant provisioned an empty root.
  local root="$DST_HOME/lunarwing"
  mkdir -p "$root/env" "$root/state"
  chmod 0700 "$DST_HOME" "$root" "$root/env" "$root/state"
  cat >"$root/env/lunarwing.env" <<ENV
DATABASE_BACKEND=postgres
DATABASE_URL=postgres://lunarwing:target@127.0.0.1:6000/lunarwing
SECRETS_MASTER_KEY=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
ENV
  chmod 0600 "$root/env/lunarwing.env"
  printf 'XMPP_JID=alpha@example.test\n' >"$root/env/xmpp-bridge.env"
  chmod 0600 "$root/env/xmpp-bridge.env"
  # A pre-existing destination volume must survive a restore of a DIFFERENT
  # volume, and must stay empty when its own volume was excluded.
  mkdir -p "$root/kimi-workspace"
  printf 'TARGET-PREEXISTING\n' >"$root/kimi-workspace/target-local.txt"
}

make_bin() {
  mkdir -p "$tmp/bin"
  # Bare `id -u` must answer 0 for the scripts' own root gates, but the
  # tenant-side child processes (run through the sudo shim, which exports
  # KAWARIMI_FAKE_TENANT=1) must see the TENANT uid so ownership checks
  # against the fixture tree hold.
  cat >"$tmp/bin/id" <<ID
#!/usr/bin/env bash
if [[ "\${1:-}" == "-u" && \$# -eq 1 ]]; then
  if [[ "\${KAWARIMI_FAKE_TENANT:-}" == 1 ]]; then
    printf '%s\n' "$fixture_uid"
  else
    printf '0\n'
  fi
elif [[ "\${1:-}" == "-u" && "\${2:-}" == alpha ]]; then
  printf '%s\n' "$fixture_uid"
elif [[ "\${1:-}" == "-g" && "\${2:-}" == alpha ]]; then
  printf '%s\n' "$fixture_gid"
elif [[ "\${1:-}" == "-un" && "\${2:-}" == alpha ]]; then
  printf 'alpha\n'
elif [[ "\${1:-}" == alpha ]]; then
  exit 0
else
  exec /usr/bin/id "\$@"
fi
ID
  cat >"$tmp/bin/getent" <<GETENT
#!/usr/bin/env bash
# Both source and destination tenants are the same OS account name; the side is
# selected by KAWARIMI_FIXTURE_HOME so each script reads its own tree.
if [[ "\${1:-}" == "passwd" && "\${2:-}" == "alpha" ]]; then
  printf 'alpha:x:%s:%s::%s:/bin/bash\n' "$fixture_uid" "$fixture_gid" "\${KAWARIMI_FIXTURE_HOME:?}"
  exit 0
fi
exit 2
GETENT
  cat >"$tmp/bin/sudo" <<'SUDO'
#!/usr/bin/env bash
if [[ "${1:-}" == -u ]]; then
  export KAWARIMI_FAKE_TENANT=1
  shift 2
fi
if [[ "${1:-}" == env ]]; then
  shift
  while [[ "${1:-}" == *=* ]]; do export "$1"; shift; done
fi
exec "$@"
SUDO
  cat >"$tmp/bin/git" <<'GIT'
#!/usr/bin/env bash
printf 'v2.2.6.0-test\n'
GIT
  cat >"$tmp/bin/docker" <<'DOCKER'
#!/usr/bin/env bash
if [[ "${1:-}" == "container" && "${2:-}" == "inspect" ]]; then
  [[ "${3:-}" == "-f" ]] && printf 'true\n'
  exit 0
fi
if [[ "${1:-}" == "inspect" ]]; then
  [[ "${2:-}" == "-f" ]] && printf 'true\n'
  exit 0
fi
if [[ "${1:-}" == "exec" ]]; then
  printf 'PGDMP-fixture\n'
  exit 0
fi
exit 0
DOCKER
  cat >"$tmp/bin/podman" <<'PODMAN'
#!/usr/bin/env bash
exec "$(dirname "$0")/docker" "$@"
PODMAN
  chmod +x "$tmp/bin/"*
}

# mt-admin stand-in for the EXPORT side: holds the boundary locks and re-enters
# export-tenant.sh exactly as the real one does.
make_export_mt_admin() {
  cat >"$tmp/export-mt-admin.sh" <<'MT'
#!/usr/bin/env bash
validate_boundary() {
  local tenant="$1" fd="${LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_FD:-}"
  local lock_file="${LUNARWING_MT_LIFECYCLE_LOCK_DIR:?}/${tenant}.lock"
  [[ "$fd" =~ ^[0-9]+$ && -e "/proc/self/fd/$fd" \
    && "$(stat -Lc '%d:%i' "/proc/self/fd/$fd")" == "$(stat -c '%d:%i' "$lock_file")" ]] \
    || exit 90
  exec 8>"$lock_file"
  ! flock -x -n 8 || exit 91
}
case "${1:-}" in
  migration-export-boundary)
    tenant="$2"; shift 2
    lock_dir="$(dirname "$0")/export-lifecycle-locks"
    mkdir -p "$lock_dir"
    exec 9>"$lock_dir/${tenant}.lock"
    flock -x 9
    exec env LUNARWING_MT_EXPORT_BOUNDARY_TENANT="$tenant" \
      LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_FD=9 \
      LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_TENANT="$tenant" \
      LUNARWING_MT_LIFECYCLE_LOCK_DIR="$lock_dir" \
      "$(dirname "$0")/export-tenant.sh" "$tenant" "$@"
    ;;
  validate-migration-export-boundary) validate_boundary "$2"; exit 0 ;;
  stop-writers) exit 0 ;;
  writers-active) printf 'stopped\n'; exit 1 ;;
esac
exit 0
MT
  chmod +x "$tmp/export-mt-admin.sh"
}

# mt-admin stand-in for the IMPORT side. add-tenant is the only arm that has to
# do real work: it must materialize the target tenant tree, because the importer
# validates target roots before restoring state and volumes.
make_import_mt_admin() {
  cat >"$tmp/import-mt-admin.sh" <<'MT'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${KAWARIMI_TEST_WORK:?}/mt-admin.log"
case "${1:-}" in
  add-tenant)
    dst="${KAWARIMI_FIXTURE_HOME:?}"
    mkdir -p "$dst/lunarwing/env" "$dst/lunarwing/state"
    chmod 0700 "$dst" "$dst/lunarwing" "$dst/lunarwing/env" "$dst/lunarwing/state"
    printf 'DATABASE_BACKEND=postgres\nDATABASE_URL=postgres://lunarwing:t@127.0.0.1:6000/lunarwing\nSECRETS_MASTER_KEY=%s\n' \
      'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' \
      >"$dst/lunarwing/env/lunarwing.env"
    chmod 0600 "$dst/lunarwing/env/lunarwing.env"
    printf 'XMPP_JID=alpha@example.test\n' >"$dst/lunarwing/env/xmpp-bridge.env"
    chmod 0600 "$dst/lunarwing/env/xmpp-bridge.env"
    exit 0
    ;;
  owner-scopes)
    # After the rekey the only remaining scope must be the target tenant.
    if [[ -f "${KAWARIMI_TEST_WORK:?}/scope-migrated" ]]; then
      printf 'alpha\t12\n'
    else
      printf 'default\t12\n'
    fi
    exit 0
    ;;
  migrate-owner-scope)
    : >"${KAWARIMI_TEST_WORK:?}/scope-migrated"
    exit 0
    ;;
  restore-tenant) exit 0 ;;
  *) exit 0 ;;
esac
MT
  chmod +x "$tmp/import-mt-admin.sh"
  cat >"$tmp/lunarwing-weechat-preflight.sh" <<'PREFLIGHT'
#!/usr/bin/env bash
exit 0
PREFLIGHT
  chmod +x "$tmp/lunarwing-weechat-preflight.sh"
}

run_export() {  # <out-dir> [extra args...]
  local out="$1"; shift
  mkdir -p "$out"
  chmod 0700 "$out"
  PATH="$tmp/bin:$PATH" \
  KAWARIMI_TEST_WORK="$tmp" \
  KAWARIMI_FIXTURE_HOME="$SRC_HOME" \
  LUNARWING_MT_ADMIN="$tmp/export-mt-admin.sh" \
  LUNARWING_PORTS_REGISTRY="$tmp/export-ports.json" \
  KAWARIMI_PASS="volume-test-passphrase" \
  bash "$EXPORT_SRC" alpha --out-dir "$out" "$@"
}

run_import() {  # <bundle> [extra args...]
  local bundle="$1"; shift
  # import-tenant.sh trusts a bundle owned by root or by the invoking sudo user;
  # the fixture runs unprivileged, so publish that identity explicitly.
  SUDO_UID="$(/usr/bin/id -u)" SUDO_USER="$(/usr/bin/id -un)" \
  PATH="$tmp/bin:$PATH" \
  KAWARIMI_TEST_WORK="$tmp" \
  KAWARIMI_FIXTURE_HOME="$DST_HOME" \
  LUNARWING_MT_ADMIN="$tmp/import-mt-admin.sh" \
  LUNARWING_PORTS_REGISTRY="$tmp/import-ports.json" \
  KAWARIMI_PASS="volume-test-passphrase" \
  bash "$IMPORT_SRC" "$bundle" --yes "$@"
}

extract_bundle() {  # <bundle> <dest>
  mkdir -p "$2"
  printf '%s\n' "volume-test-passphrase" | 7z x -o"$2" -y "$1" >/dev/null 2>&1
}

check_skills() {  # <case> <bundle> <extracted-dir> <skills:0|1> <installed:0|1>
  local label="$1" bundle="$2" dir="$3" listing archive path expected
  local DST_HOME="$tmp/$label-target/alpha"
  local root="$DST_HOME/lunarwing"
  if [[ "$label" != legacy ]]; then
    listing="$(tar -tzf "$dir/state.tar.gz")"
    assert_not_contains "$label: no user skills in state" "$listing" 'state/skills/'
    assert_not_contains "$label: no installed skills in state" "$listing" 'state/installed_skills/'
    listing="$(for archive in "$dir"/*.tar.gz; do tar -tzf "$archive" || exit 1; done)"
  fi
  make_target_tree
  run_import "$bundle" >"$tmp/$label-import.log" 2>&1 || {
    cat "$tmp/$label-import.log"; fail "$label import failed"; exit 1
  }
  assert_file_exists "$label: unrelated state restored" "$root/state/xmpp/omemo-store.json"
  for path in state/skills/demo-skill/{SKILL.md,reference.md} state/installed_skills/installed.txt; do
    expected="$4"
    if [[ "$path" == state/installed_skills/* ]]; then expected="$5"; fi
    if [[ "$label" != legacy ]]; then
      assert_equals "$label: bundle copies of $path" "$(grep -Fxc "$path" <<<"$listing" || true)" "$expected"
    fi
    if [[ "$expected" == 1 ]]; then
      if cmp -s "$SRC_HOME/lunarwing/$path" "$root/$path"; then pass "$label: restored $path"
      else fail "$label: missing or changed $path"; fi
    else
      assert_file_absent "$label: omitted $path" "$root/$path"
    fi
  done
}

# ---------------------------------------------------------------------------
echo "=== setup ==="
make_bin
make_source_tree
make_export_mt_admin
make_import_mt_admin
printf '{"tenants":{"alpha":{"enable_darkirc":false}}}\n' >"$tmp/export-ports.json"
printf '{"tenants":{}}\n' >"$tmp/import-ports.json"

# Both scripts resolve the shared volume catalog next to themselves, and the
# mt-admin shims re-enter export-tenant.sh from their own directory. Copy the
# real sources (and the library) into the fixture so that sibling resolution
# works exactly as it does in a real install.
cp "$EXPORT_SRC" "$tmp/export-tenant.sh"
cp "$IMPORT_SRC" "$tmp/import-tenant.sh"
cp "$VOLUMES_SRC" "$tmp/kawarimi-volumes.sh"
chmod +x "$tmp/export-tenant.sh" "$tmp/import-tenant.sh"
EXPORT_SRC="$tmp/export-tenant.sh"
IMPORT_SRC="$tmp/import-tenant.sh"

# ---------------------------------------------------------------------------
echo ""
echo "=== default export carries NO volumes ==="
plain_out="$tmp/plain-out"
run_export "$plain_out" >"$tmp/plain-export.log" 2>&1 || {
  cat "$tmp/plain-export.log"; fail "default export failed"; exit 1
}
plain_bundle="$(printf '%s\n' "$plain_out/"*.7z)"
[[ -f "$plain_bundle" ]] || { fail "default export wrote no bundle"; exit 1; }
# import-tenant.sh requires an owner-controlled single-link 0600 source.
chmod 0600 "$plain_bundle"
extract_bundle "$plain_bundle" "$tmp/plain-extracted"
plain_members="$(find "$tmp/plain-extracted" -maxdepth 2 -name 'volume-*.tar.gz' | wc -l)"
assert_equals "default export has zero volume members" "$plain_members" "0"
assert_file_absent "default export writes no volume manifest" \
  "$(find "$tmp/plain-extracted" -maxdepth 2 -name manifest-volumes.env -print -quit)"
plain_meta="$(find "$tmp/plain-extracted" -name meta.txt -print -quit)"
assert_contains "default export records an empty volumes= key" \
  "$(cat "$plain_meta")" "volumes="
check_skills plain "$plain_bundle" "$tmp/plain-extracted" 0 0

for spec in opencode-workspace skills installed-skills skills,installed-skills; do
  run_export "$tmp/$spec-out" --with-volume "$spec" >"$tmp/$spec-export.log" 2>&1 || {
    cat "$tmp/$spec-export.log"; fail "$spec export failed"; exit 1
  }
  bundle="$(printf '%s\n' "$tmp/$spec-out/"*.7z)"
  extract_bundle "$bundle" "$tmp/$spec-extracted"
  case "$spec" in
    opencode-workspace) expected=(0 0) ;;
    skills) expected=(1 0) ;;
    installed-skills) expected=(0 1) ;;
    skills,installed-skills) expected=(1 1) ;;
  esac
  check_skills "$spec" "$bundle" "$tmp/$spec-extracted" "${expected[@]}"
done

# Pre-WI#312 bundles carried both trees in generic state without volume metadata.
cp -r "$tmp/plain-extracted" "$tmp/legacy"
sed -i '/^volumes=/d' "$tmp/legacy/meta.txt"
tar czf "$tmp/legacy/state.tar.gz" -C "$SRC_HOME/lunarwing" state
tar cf "$tmp/legacy.tar" -C "$tmp/legacy" .
chmod 0600 "$tmp/legacy.tar"
check_skills legacy "$tmp/legacy.tar" "$tmp/legacy" 1 1

# ---------------------------------------------------------------------------
echo ""
echo "=== selective export: include opencode-workspace + skills, exclude kimi-workspace ==="
sel_out="$tmp/sel-out"
run_export "$sel_out" --with-volume opencode-workspace --with-volume skills \
  >"$tmp/sel-export.log" 2>&1 || {
  cat "$tmp/sel-export.log"; fail "selective export failed"; exit 1
}
sel_bundle="$(printf '%s\n' "$sel_out/"*.7z)"
chmod 0600 "$sel_bundle"
extract_bundle "$sel_bundle" "$tmp/sel-extracted"

assert_file_exists "bundle carries the included volume member" \
  "$(find "$tmp/sel-extracted" -name 'volume-opencode-workspace.tar.gz' -print -quit)"
assert_file_exists "bundle carries the skills volume member" \
  "$(find "$tmp/sel-extracted" -name 'volume-skills.tar.gz' -print -quit)"
assert_file_absent "bundle carries NO member for the excluded volume" \
  "$(find "$tmp/sel-extracted" -name 'volume-kimi-workspace.tar.gz' -print -quit)"

echo ""
echo "=== the excluded marker NEVER entered the archive ==="
# Check every carried member, not just the volume ones: the marker must be
# absent from the whole sealed bundle.
excluded_found=0
while IFS= read -r member; do
  if grep -q 'leave-me-behind\|kimi-workspace' < <(tar -tzf "$member" 2>/dev/null); then
    excluded_found=1
    printf '        %s leaks the excluded volume\n' "$member"
  fi
done < <(find "$tmp/sel-extracted" -name '*.tar.gz')
assert_equals "no archive member mentions the excluded volume" "$excluded_found" "0"

included_payload="$(tar -xzOf "$(find "$tmp/sel-extracted" -name 'volume-opencode-workspace.tar.gz' -print -quit)" \
  opencode-workspace/keep-me.txt 2>/dev/null || true)"
assert_contains "included archive holds the marker file" "$included_payload" "INCLUDED-VOLUME-MARKER"

echo ""
echo "=== the archive root is the catalog root, not a free-form path ==="
oc_listing="$(tar -tzf "$(find "$tmp/sel-extracted" -name 'volume-opencode-workspace.tar.gz' -print -quit)" | head -20)"
assert_contains "included archive is rooted at opencode-workspace/" "$oc_listing" "opencode-workspace/"
assert_not_contains "included archive has no absolute paths" "$oc_listing" "/opencode-workspace"
skills_listing="$(tar -tzf "$(find "$tmp/sel-extracted" -name 'volume-skills.tar.gz' -print -quit)" | head -20)"
assert_contains "skills archive is rooted at state/skills/" "$skills_listing" "state/skills"

echo ""
echo "=== manifest-volumes.env lists exactly the carried volumes ==="
sel_manifest="$(find "$tmp/sel-extracted" -name manifest-volumes.env -print -quit)"
assert_file_exists "selective export writes a volume manifest" "$sel_manifest"
sel_manifest_body="$(cat "$sel_manifest")"
assert_contains "manifest declares the included volume" "$sel_manifest_body" "VOLUME_OPENCODE_WORKSPACE=opencode-workspace"
assert_contains "manifest declares the skills volume" "$sel_manifest_body" "VOLUME_SKILLS=skills"
assert_not_contains "manifest does not declare the excluded volume" "$sel_manifest_body" "kimi-workspace"

sel_meta="$(find "$tmp/sel-extracted" -name meta.txt -print -quit)"
assert_contains "meta.txt records the carried volumes" "$(cat "$sel_meta")" "opencode-workspace"

# ---------------------------------------------------------------------------
echo ""
echo "=== fresh import restores ONLY the included volumes ==="
make_target_tree
rm -f "$tmp/mt-admin.log"
run_import "$sel_bundle" >"$tmp/sel-import.log" 2>&1 || {
  cat "$tmp/sel-import.log"; fail "selective import failed"; exit 1
}

dst_root="$DST_HOME/lunarwing"
assert_file_exists "import restored the included marker file" \
  "$dst_root/opencode-workspace/keep-me.txt"
assert_contains "restored marker has the source content" \
  "$(cat "$dst_root/opencode-workspace/keep-me.txt" 2>/dev/null || true)" "INCLUDED-VOLUME-MARKER"
assert_file_exists "import restored the nested tree" \
  "$dst_root/opencode-workspace/nested/deep/file.txt"
if cmp -s "$dst_root/opencode-workspace/keep-me.txt" "$dst_root/opencode-workspace/second.txt" \
    && [[ ! "$dst_root/opencode-workspace/keep-me.txt" -ef "$dst_root/opencode-workspace/second.txt" ]]; then
  pass "hard-linked source files restored as independent copies"
else
  fail "hard-linked source files restored as independent copies"
fi

for kind in fifo symlink; do
  entry="$SRC_HOME/lunarwing/opencode-workspace/$kind"
  case "$kind" in
    fifo) mkfifo "$entry" ;;
    symlink) ln -s ../kimi-workspace/leave-me-behind.txt "$entry" ;;
  esac
  if run_export "$tmp/$kind-out" --with-volume opencode-workspace >"$tmp/$kind.log" 2>&1; then
    fail "export accepted a $kind"
  else
    assert_contains "export refuses $kind" "$(cat "$tmp/$kind.log")" 'link or special file'
  fi
  rm "$entry"
done

echo ""
echo "=== restored ownership is the TARGET tenant, not the source numbering ==="
restored_owner="$(stat -c '%u' "$dst_root/opencode-workspace/keep-me.txt" 2>/dev/null || echo missing)"
assert_equals "restored file is owned by the target tenant uid" "$restored_owner" "$fixture_uid"
restored_dir_owner="$(stat -c '%u' "$dst_root/opencode-workspace" 2>/dev/null || echo missing)"
assert_equals "restored volume root is owned by the target tenant uid" "$restored_dir_owner" "$fixture_uid"

echo ""
echo "=== the excluded volume did NOT come across ==="
assert_file_absent "excluded volume marker is absent on the target" \
  "$dst_root/kimi-workspace/leave-me-behind.txt"
assert_file_exists "the target's own pre-existing kimi content survived" \
  "$dst_root/kimi-workspace/target-local.txt"

echo ""
echo "=== a restored skill loads with its sidecar ==="
assert_file_exists "restored skill has SKILL.md" \
  "$dst_root/state/skills/demo-skill/SKILL.md"
assert_file_exists "restored skill has its sidecar" \
  "$dst_root/state/skills/demo-skill/reference.md"
assert_contains "restored SKILL.md keeps its frontmatter name" \
  "$(cat "$dst_root/state/skills/demo-skill/SKILL.md" 2>/dev/null || true)" "name: demo-skill"
assert_contains "restored sidecar keeps its content" \
  "$(cat "$dst_root/state/skills/demo-skill/reference.md" 2>/dev/null || true)" "sidecar payload"

echo ""
echo "=== restored skills are owned by the target tenant ==="
skill_owner="$(stat -c '%u' "$dst_root/state/skills/demo-skill/SKILL.md" 2>/dev/null || echo missing)"
assert_equals "restored skill is owned by the target tenant uid" "$skill_owner" "$fixture_uid"

echo ""
echo "=== generic state restore is unaffected by WI#312 ==="
assert_file_exists "generic state archive still restores" "$dst_root/state/xmpp/omemo-store.json"

# ---------------------------------------------------------------------------
echo ""
echo "=== export refuses an unknown volume before quiescence ==="
set +e
bad_output="$(
  PATH="$tmp/bin:$PATH" \
  KAWARIMI_TEST_WORK="$tmp" \
  KAWARIMI_FIXTURE_HOME="$SRC_HOME" \
  LUNARWING_MT_ADMIN="$tmp/export-mt-admin.sh" \
  LUNARWING_PORTS_REGISTRY="$tmp/export-ports.json" \
  KAWARIMI_PASS="volume-test-passphrase" \
  bash "$EXPORT_SRC" alpha --out-dir "$tmp/bad-out" --with-volume not-a-volume 2>&1
)"
bad_rc=$?
set -e
if [[ "$bad_rc" -ne 0 ]]; then
  pass "unknown volume aborts the export"
else
  fail "unknown volume aborts the export"
fi
assert_contains "unknown volume names the offender" "$bad_output" "unknown volume 'not-a-volume'"
assert_file_absent "unknown volume wrote no bundle" "$tmp/bad-out"

echo ""
echo "=== import refuses a volume member outside the catalog ==="
# Forge a bundle whose volume member is not a catalog entry.
forge="$tmp/forge"
mkdir -p "$forge/bundle-src"
cp "$tmp/sel-extracted"/* "$forge/bundle-src/" 2>/dev/null || true
cp "$(find "$tmp/sel-extracted" -name meta.txt -print -quit)" "$forge/bundle-src/meta.txt"
printf 'forged\n' >"$forge/bundle-src/volume-not-a-volume.tar.gz"
tar czf "$forge/bundle-src/volume-not-a-volume.tar.gz" -C "$forge/bundle-src" . 2>/dev/null || true
# Build a plain tar bundle carrying the forged member.
rm -f "$forge/bundle-src/volume-not-a-volume.tar.gz"
mkdir -p "$forge/stage/volume-not-a-volume"
printf 'forged\n' >"$forge/stage/volume-not-a-volume/file.txt"
tar czf "$forge/bundle-src/volume-not-a-volume.tar.gz" -C "$forge/stage" volume-not-a-volume
rm -f "$forge/forged.tar"
tar cf "$forge/forged.tar" -C "$forge/bundle-src" .
chmod 0600 "$forge/forged.tar"

set +e
forged_output="$(
  SUDO_UID="$(/usr/bin/id -u)" SUDO_USER="$(/usr/bin/id -un)" \
  PATH="$tmp/bin:$PATH" \
  KAWARIMI_TEST_WORK="$tmp" \
  KAWARIMI_FIXTURE_HOME="$DST_HOME" \
  LUNARWING_MT_ADMIN="$tmp/import-mt-admin.sh" \
  LUNARWING_PORTS_REGISTRY="$tmp/import-ports.json" \
  KAWARIMI_IMPORT_STAGE_ROOT="$tmp/import-stage" \
  bash "$IMPORT_SRC" "$forge/forged.tar" --yes 2>&1
)"
forged_rc=$?
set -e
if [[ "$forged_rc" -ne 0 ]]; then
  pass "import refuses an out-of-catalog volume member"
else
  fail "import refuses an out-of-catalog volume member"
fi
printf '        [forged refusal]: %s\n' "$(printf '%s\n' "$forged_output" | tail -2 | tr '\n' ' ')"
assert_contains "refusal is the volume-catalog refusal, not an earlier gate" \
  "$forged_output" "not in the volume catalog"
assert_contains "refusal names the out-of-catalog member" "$forged_output" "not-a-volume"

echo ""
echo "=== import refuses a volume archive that escapes its catalog root ==="
escape="$tmp/escape"
mkdir -p "$escape/bundle-src" "$escape/stage"
cp "$(find "$tmp/sel-extracted" -name meta.txt -print -quit)" "$escape/bundle-src/meta.txt"
printf 'PGDMP-fixture\n' >"$escape/bundle-src/db.dump"
printf 'SECRETS_MASTER_KEY=%s\n' "$(printf 'a%.0s' {1..64})" >"$escape/bundle-src/manifest-lunarwing.env"
mkdir -p "$escape/stage/opencode-workspace"
printf 'evil\n' >"$escape/stage/opencode-workspace/ok.txt"
# A member that walks out of the volume root into the tenant's env directory.
tar czf "$escape/bundle-src/volume-opencode-workspace.tar.gz" -C "$escape/stage" \
  --transform 's|^opencode-workspace/ok.txt|opencode-workspace/../../env/pwned.txt|' \
  opencode-workspace 2>/dev/null || \
  tar czf "$escape/bundle-src/volume-opencode-workspace.tar.gz" -C "$escape/stage" opencode-workspace
tar cf "$escape/escape.tar" -C "$escape/bundle-src" .
chmod 0600 "$escape/escape.tar"

set +e
escape_output="$(
  SUDO_UID="$(/usr/bin/id -u)" SUDO_USER="$(/usr/bin/id -un)" \
  PATH="$tmp/bin:$PATH" \
  KAWARIMI_TEST_WORK="$tmp" \
  KAWARIMI_FIXTURE_HOME="$DST_HOME" \
  LUNARWING_MT_ADMIN="$tmp/import-mt-admin.sh" \
  LUNARWING_PORTS_REGISTRY="$tmp/import-ports.json" \
  KAWARIMI_IMPORT_STAGE_ROOT="$tmp/import-stage" \
  bash "$IMPORT_SRC" "$escape/escape.tar" --yes 2>&1
)"
escape_rc=$?
set -e
if [[ "$escape_rc" -ne 0 ]]; then
  pass "import refuses a traversal member in a volume archive"
else
  fail "import refuses a traversal member in a volume archive"
  printf '%s\n' "$escape_output" | tail -5
fi
printf '        [escape refusal]: %s\n' "$(printf '%s\n' "$escape_output" | tail -2 | tr '\n' ' ')"
assert_contains "refusal is the volume-archive path refusal, not an earlier gate" \
  "$escape_output" "volume archive"
assert_file_absent "traversal never wrote into the tenant env dir" \
  "$DST_HOME/lunarwing/env/pwned.txt"

# ---------------------------------------------------------------------------
echo ""
if [[ "$failures" -eq 0 ]]; then
  echo "ALL TESTS PASSED"
  exit 0
fi
echo "$failures TEST(S) FAILED"
exit 1
