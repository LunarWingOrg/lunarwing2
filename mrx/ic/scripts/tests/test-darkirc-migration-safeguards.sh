#!/usr/bin/env bash
# Regression coverage for the shell-side DarkIRC migration boundary.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
IC_DIR="$(cd -- "$SCRIPT_DIR/../.." && pwd)"
EXPORT_SRC="$IC_DIR/scripts/export-tenant.sh"
IMPORT_SRC="$IC_DIR/scripts/import-tenant.sh"
TEST_STAGE_PARENT="${HOME:?HOME must identify a secure test-stage ancestor}"
export KAWARIMI_IMPORT_STAGE_ROOT="$TEST_STAGE_PARENT/.lunarwing-darkirc-import-stage.$$"
SUDO_UID="$(id -u)"
SUDO_USER="$(id -un)"
export SUDO_UID SUDO_USER

failures=0

fail() {
  printf '  FAIL: %s\n' "$1"
  failures=$((failures + 1))
}

pass() {
  printf '  PASS: %s\n' "$1"
}

assert_file_contains() {
  local label="$1" file="$2" needle="$3"
  if grep -qF -- "$needle" "$file"; then
    pass "$label"
  else
    fail "$label"
    printf '        missing: %s\n' "$needle"
  fi
}

assert_file_not_matches() {
  local label="$1" file="$2" pattern="$3"
  if rg -n --pcre2 "$pattern" "$file" >/dev/null 2>&1; then
    fail "$label"
    rg -n --pcre2 "$pattern" "$file" || true
  else
    pass "$label"
  fi
}

assert_contains() {
  local label="$1" haystack="$2" needle="$3"
  if [[ "$haystack" == *"$needle"* ]]; then
    pass "$label"
  else
    fail "$label"
    printf '        missing: %s\n' "$needle"
  fi
}

assert_not_contains() {
  local label="$1" haystack="$2" pattern="$3"
  if printf '%s\n' "$haystack" | rg -q --pcre2 "$pattern"; then
    fail "$label"
    printf '%s\n' "$haystack" | rg -n --pcre2 "$pattern" || true
  else
    pass "$label"
  fi
}

echo "=== shell lifecycle and archive guards ==="
assert_file_not_matches \
  "export delegates lifecycle instead of calling init directly" \
  "$EXPORT_SRC" 'systemctl|rc-service'
assert_file_contains \
  "export uses mt-admin writer quiesce contract" \
  "$EXPORT_SRC" "stop-writers"
assert_file_contains \
  "export enters retained mt-admin migration boundary" \
  "$EXPORT_SRC" "migration-export-boundary"
assert_file_contains \
  "mt-admin passes inherited lifecycle lock descriptor" \
  "$IC_DIR/scripts/mt-admin-lib/04-tenant-lifecycle.sh" "LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_FD"
assert_file_contains \
  "export excludes DarkIRC from generic state archive" \
  "$EXPORT_SRC" "state/darkirc"
assert_file_contains \
  "import defensively excludes DarkIRC from state restore" \
  "$IMPORT_SRC" "state/darkirc"
assert_file_contains \
  "export uses the structured contact manifest name" \
  "$EXPORT_SRC" "darkirc-contacts-v1.json"
assert_file_contains \
  "import stages the structured contact manifest through mt-admin" \
  "$IMPORT_SRC" "stage-migration"
assert_file_not_matches \
  "export never copies DarkIRC manifest through WORK/tmp" \
  "$EXPORT_SRC" 'WORK[^\n]*darkirc-contacts-v1|cp[^\n]*(/tmp|\$WORK)[^\n]*DARKIRC'
assert_file_contains \
  "export pins the manifest in the protected migration directory" \
  "$EXPORT_SRC" "DARKIRC_PIN_DIR"
assert_file_contains \
  "import streams the manifest from the outer bundle" \
  "$IMPORT_SRC" "tar -xOf \"\$BUNDLE\""
assert_file_contains \
  "export validates the credential output directory" \
  "$EXPORT_SRC" "validate_export_output_dir"
assert_file_contains \
  "import pins the bundle before validation and extraction" \
  "$IMPORT_SRC" "BUNDLE_SOURCE"

echo "=== export settled-ledger vocabulary matches the Rust validator ==="
# WI#1148: the shell allowlist and validate_ledger's contact allowlist are two
# hand-maintained copies of one vocabulary and had drifted in both directions —
# Installed was refused by the shell and accepted by Rust, while
# PeerVerified/Revoked/Expired/Cancelled cleared the friendly preflight and then
# failed inside the helper. Keep them in step.
RUST_SRC="$IC_DIR/src/darkirc_key_manager.rs"
# The settled contact vocabulary now lives in one named production const that
# validate_ledger reads through ledger_contact_state_permits_migration. Read
# the const, not the validator body: the validator no longer spells the names
# out, so scanning it for literals would find nothing and silently pass.
rust_settled="$(sed -n '/^const SETTLED_LEDGER_CONTACT_STATES/,/\];[[:space:]]*$/p' "$RUST_SRC" \
  | grep -oE '"[A-Za-z-]+"' \
  | tr -d '"' | sort -u | tr '\n' ' ' || true)"
# A refactor that moved or renamed the const must fail loudly rather than let
# the parity check compare two empty strings.
if [[ -z "$rust_settled" ]]; then
  fail "settled vocabulary const was not found in $RUST_SRC"
fi
shell_settled="$(sed -n '/^darkirc_ledger_unresolved()/,/^}/p' "$EXPORT_SRC" \
  | sed -n '/^\s*| \[/,/index(\$state)/p' \
  | grep -oE '"[A-Za-z-]+"' \
  | tr -d '"' | sort -u | tr '\n' ' ' || true)"
if [[ -n "$rust_settled" && -n "$shell_settled" && "$rust_settled" == "$shell_settled" ]]; then
  pass "export ledger allowlist matches the Rust settled vocabulary ($shell_settled)"
else
  fail "export ledger allowlist matches the Rust settled vocabulary"
  printf '        rust:  %s\n        shell: %s\n' "$rust_settled" "$shell_settled"
fi
# Stage B settled LocallyActivated and Stage C settled PeerVerified, so neither
# is forbidden here. Every other later-stage state — including RolledBack,
# VerificationOverdue and VerificationFailed, which implemented paths write but
# which still carry an unfinished decision — must stay absent from the
# allowlist. Scan the jq allowlist expression itself, as the parity check
# above does: the surrounding prose names forbidden states to explain why they
# are refused, and documentation is not acceptance.
export_allowlist="$(sed -n '/^darkirc_ledger_unresolved()/,/^}/p' "$EXPORT_SRC" \
  | sed -n '/^\s*| \[/,/index(\$state)/p')"
if [[ -z "$export_allowlist" ]]; then
  fail "export allowlist expression was not found in $EXPORT_SRC"
else
  assert_not_contains \
    "export does not accept ledger states the Rust validator rejects" \
    "$export_allowlist" 'Revoked|Expired|Cancelled|VerificationOverdue|VerificationFailed|RolledBack'
if [[ "$export_allowlist" == *PeerVerified* ]]; then
  pass "export allowlist accepts the Stage C settled state PeerVerified"
else
  fail "export allowlist accepts the Stage C settled state PeerVerified"
fi
fi

echo "=== unsafe archive rejection happens before mt-admin mutation ==="
tmp="$(mktemp -d)"
# This refusal tests the literal /tmp policy even when the executable fixtures
# live under a different TMPDIR (for example, on hosts with a noexec /tmp).
forbidden_stage="$(mktemp -d /tmp/lunarwing-forbidden-stage.XXXXXX)"
trap 'rm -rf "$tmp" "$forbidden_stage" "$KAWARIMI_IMPORT_STAGE_ROOT"' EXIT
mkdir -p "$tmp/scripts" "$tmp/bin" "$tmp/bundle/state/darkirc"
cp "$IMPORT_SRC" "$tmp/scripts/import-tenant.sh"
cp "$IC_DIR/scripts/kawarimi-volumes.sh" "$tmp/scripts/"
chmod +x "$tmp/scripts/import-tenant.sh"

cat >"$tmp/scripts/lunarwing-mt-admin.sh" <<'MT'
#!/usr/bin/env bash
case "${1:-}" in
  restore-tenant) ;;
  owner-scopes) ;;
esac
printf '%s\n' "$*" >> "${DARKIRC_IMPORT_TEST_WORK:?}/mt.log"
exit 99
MT
chmod +x "$tmp/scripts/lunarwing-mt-admin.sh"
cat >"$tmp/scripts/lunarwing-weechat-preflight.sh" <<'PREFLIGHT'
#!/usr/bin/env bash
exit 0
PREFLIGHT
chmod +x "$tmp/scripts/lunarwing-weechat-preflight.sh"

cat >"$tmp/bin/id" <<'ID'
#!/usr/bin/env bash
if [[ "${1:-}" == "-u" && $# -eq 1 ]]; then
  printf '0\n'
elif [[ "${1:-}" == "-u" && "${2:-}" == -- && "${3:-}" == "${SUDO_USER:-}" ]]; then
  printf '%s\n' "${SUDO_UID:?}"
else
  exec /usr/bin/id "$@"
fi
ID
chmod +x "$tmp/bin/id"

cat >"$tmp/bin/jq" <<'JQ'
#!/usr/bin/env bash
exec /usr/bin/jq "$@"
JQ
chmod +x "$tmp/bin/jq"

cat >"$tmp/bundle/meta.txt" <<'META'
tenant=alpha
source_version=test
db_backend=postgres
darkirc_enabled=true
darkirc_scope_id=00112233445566778899aabbccddeeff
source_quiesced=true
META
printf 'not-a-real-pgdump\n' >"$tmp/bundle/db.dump"
cat >"$tmp/bundle/manifest-lunarwing.env" <<'ENV'
SECRETS_MASTER_KEY=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
ENV
printf 'secret contact material\n' >"$tmp/bundle/state/darkirc/darkirc_config.toml"
tar cf "$tmp/unsafe.tar" -C "$tmp/bundle" .
chmod 0600 "$tmp/unsafe.tar"
printf '{"tenants":{}}\n' >"$tmp/ports.json"

if PATH="$tmp/bin:$PATH" \
   KAWARIMI_IMPORT_STAGE_ROOT="$forbidden_stage" \
   LUNARWING_PORTS_REGISTRY="$tmp/ports.json" \
   DARKIRC_IMPORT_TEST_WORK="$tmp" \
   bash "$tmp/scripts/import-tenant.sh" "$tmp/unsafe.tar" --yes \
     >"$tmp/tmp-stage.out" 2>&1; then
  fail "import rejects secret-bearing staging under /tmp"
elif ! grep -Fq 'absolute non-/tmp path' "$tmp/tmp-stage.out"; then
  fail "import rejects secret-bearing staging under /tmp"
else
  pass "import rejects secret-bearing staging under /tmp"
fi

if PATH="$tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$tmp/ports.json" \
   DARKIRC_IMPORT_TEST_WORK="$tmp" \
   bash "$tmp/scripts/import-tenant.sh" "$tmp/unsafe.tar" --yes >"$tmp/import.out" 2>&1; then
  fail "import rejects archive containing state/darkirc"
else
  pass "import rejects archive containing state/darkirc"
fi
if [[ ! -s "$tmp/mt.log" ]]; then
  pass "unsafe archive rejection occurs before mt-admin mutation"
else
  fail "unsafe archive rejection occurs before mt-admin mutation"
  cat "$tmp/mt.log"
fi

mkdir -p "$tmp/aliased-duplicate-src"
cp "$tmp/bundle/meta.txt" "$tmp/bundle/db.dump" \
  "$tmp/bundle/manifest-lunarwing.env" "$tmp/aliased-duplicate-src/"
tar cf "$tmp/aliased-duplicate.tar" -C "$tmp/aliased-duplicate-src" .
tar --append --file "$tmp/aliased-duplicate.tar" \
  --transform='s#^\./#././#' -C "$tmp/aliased-duplicate-src" ./meta.txt
chmod 0600 "$tmp/aliased-duplicate.tar"
: >"$tmp/mt.log"
if PATH="$tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$tmp/ports.json" \
   DARKIRC_IMPORT_TEST_WORK="$tmp" \
   bash "$tmp/scripts/import-tenant.sh" "$tmp/aliased-duplicate.tar" --yes \
     >"$tmp/aliased-duplicate.out" 2>&1; then
  fail "import rejects canonically duplicate bundle paths"
elif ! grep -Fq 'duplicate path' "$tmp/aliased-duplicate.out"; then
  fail "import rejects canonically duplicate bundle paths"
  cat "$tmp/aliased-duplicate.out"
elif [[ -s "$tmp/mt.log" ]]; then
  fail "canonical duplicate rejection occurs before mt-admin mutation"
  cat "$tmp/mt.log"
else
  pass "import rejects canonically duplicate bundle paths"
  pass "canonical duplicate rejection occurs before mt-admin mutation"
fi

make_nested_bundle() {
  local root="$1" archive_source="$2"
  mkdir -p "$root"
  cat >"$root/meta.txt" <<'META'
tenant=alpha
source_version=test
db_backend=postgres
darkirc_enabled=false
darkirc_migration=false
source_quiesced=true
META
  cp "$tmp/bundle/db.dump" "$root/db.dump"
  cp "$tmp/bundle/manifest-lunarwing.env" "$root/manifest-lunarwing.env"
  tar czf "$root/state.tar.gz" -C "$archive_source" .
  tar cf "$root.tar" -C "$root" .
  chmod 0600 "$root.tar"
}

assert_import_rejected_before_mutation() {
  local label="$1" bundle="$2" output="$3"
  : >"$tmp/mt.log"
  if PATH="$tmp/bin:$PATH" \
     LUNARWING_PORTS_REGISTRY="$tmp/ports.json" \
     DARKIRC_IMPORT_TEST_WORK="$tmp" \
     bash "$tmp/scripts/import-tenant.sh" "$bundle" --yes >"$output" 2>&1; then
    fail "$label"
  elif [[ -s "$tmp/mt.log" ]]; then
    fail "$label before mt-admin mutation"
    cat "$tmp/mt.log"
  else
    pass "$label"
    pass "$label before mt-admin mutation"
  fi
}

mkdir -p "$tmp/sibling-state/env"
printf 'overwrite\n' >"$tmp/sibling-state/env/lunarwing.env"
make_nested_bundle "$tmp/sibling-bundle" "$tmp/sibling-state"
assert_import_rejected_before_mutation \
  "import rejects state archive members outside state/" \
  "$tmp/sibling-bundle.tar" "$tmp/sibling.out"

mkdir -p "$tmp/special-state/state"
mkfifo "$tmp/special-state/state/blocked.fifo"
make_nested_bundle "$tmp/special-bundle" "$tmp/special-state"
assert_import_rejected_before_mutation \
  "import rejects non-regular state archive members" \
  "$tmp/special-bundle.tar" "$tmp/special.out"

echo "=== dotenv manifest allowlist guards ==="
mkdir -p "$tmp/invalid-manifest"
cat >"$tmp/invalid-manifest/meta.txt" <<'META'
tenant=alpha
source_version=test
db_backend=postgres
darkirc_enabled=false
darkirc_migration=false
source_quiesced=true
META
cp "$tmp/bundle/db.dump" "$tmp/invalid-manifest/db.dump"
cat >"$tmp/invalid-manifest/manifest-lunarwing.env" <<'ENV'
SECRETS_MASTER_KEY=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
UNEXPECTED_IMPORT_KEY=must-be-rejected
ENV
tar cf "$tmp/invalid-manifest.tar" -C "$tmp/invalid-manifest" .
chmod 0600 "$tmp/invalid-manifest.tar"
assert_import_rejected_before_mutation \
  "import rejects dotenv keys outside the carried allowlist" \
  "$tmp/invalid-manifest.tar" "$tmp/invalid-manifest.out"

echo "=== export excludes generic DarkIRC state and blocks unsettled state ==="
# Root export validation intentionally rejects /tmp as a writable ancestor.
if [[ "$EUID" -eq 0 ]]; then
  export_tmp="$(mktemp -d /run/lunarwing-darkirc-export-test.XXXXXX)"
else
  export_tmp="$(mktemp -d)"
fi
mkdir -p "$export_tmp/bin" "$export_tmp/scripts" \
  "$export_tmp/home/alpha/lunarwing/env" \
  "$export_tmp/home/alpha/lunarwing/state/darkirc" \
  "$export_tmp/home/alpha/lunarwing/state/xmpp"
cp "$EXPORT_SRC" "$export_tmp/scripts/export-tenant.sh"
cp "$IC_DIR/scripts/kawarimi-volumes.sh" "$export_tmp/scripts/"
chmod +x "$export_tmp/scripts/export-tenant.sh"

cat >"$export_tmp/scripts/lunarwing-mt-admin.sh" <<'MT'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$(dirname "$0")/../mt.log"
validate_boundary() {
  tenant="$1"
  fd="${LUNARWING_MT_INHERITED_LIFECYCLE_LOCK_FD:-}"
  lock_file="${LUNARWING_MT_LIFECYCLE_LOCK_DIR:?}/${tenant}.lock"
  [[ "$fd" =~ ^[0-9]+$ && -e "/proc/self/fd/$fd" \
    && "$(stat -Lc '%d:%i' "/proc/self/fd/$fd")" == "$(stat -c '%d:%i' "$lock_file")" ]] \
    || exit 90
  exec 8>"$lock_file"
  ! flock -x -n 8 || exit 91
}
case "${1:-}" in
  migration-export-boundary)
    tenant="$2"
    shift 2
    lock_dir="$(dirname "$0")/lifecycle-locks"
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
  darkirc-contact)
    case "${2:-}" in
      migration-ready)
        # Model mt-admin's write-capable registry init even on refusal.
        registry="${LUNARWING_PORTS_REGISTRY:?}"
        if jq -e '.version == 18' "$registry" >/dev/null; then
          jq '.version = 19' "$registry" >"$registry.next" || exit 1
          mv "$registry.next" "$registry" || exit 1
        fi
        jq -e --arg tenant "$3" '.tenants[$tenant].enable_darkirc == true' "$registry" >/dev/null || exit 1
        exec "$(dirname "$0")/fixture-migration-ready"
        ;;
      export-migration)
        umask 077
        manifest="$(dirname "$0")/../home/$3/lunarwing/state/darkirc/key-exchange/darkirc-contacts-v1.json"
        printf '{"schema":"darkirc-contacts-v1","contacts":[]}\n' >"$manifest"
        ;;
      validate-migration) jq -e '.schema == "darkirc-contacts-v1"' >/dev/null ;;
      *) exit 1 ;;
    esac
    ;;
  stop-writers) exit 0 ;;
  writers-active)
    # This export fixture has no active-writers scenario: answer the contract
    # word for "stopped" (rc 1 + stdout) so the FL-5 rc+stdout caller check
    # passes; precondition-error coverage lives in the kawarimi harness.
    printf 'stopped\n'
    exit 1
    ;;
  *) exit 0 ;;
esac
MT
chmod +x "$export_tmp/scripts/lunarwing-mt-admin.sh"
printf '{"tenants":{"alpha":{"enable_darkirc":false}}}\n' >"$export_tmp/ports.json"
cat >"$export_tmp/home/alpha/lunarwing/env/lunarwing.env" <<'ENV'
DATABASE_BACKEND=postgres
DATABASE_URL=postgres://lunarwing@localhost/lunarwing
SECRETS_MASTER_KEY=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
ENV
chmod 0600 "$export_tmp/home/alpha/lunarwing/env/lunarwing.env"
chmod 0700 "$export_tmp/home/alpha/lunarwing/state/darkirc"
printf 'safe omemo state\n' >"$export_tmp/home/alpha/lunarwing/state/xmpp/session.db"

fixture_uid="$(id -u)"
fixture_gid="$(id -g)"
cat >"$export_tmp/bin/id" <<ID
#!/usr/bin/env bash
if [[ "\${1:-}" == "-u" && \$# -eq 1 ]]; then printf '0\n'; exit 0; fi
if [[ "\${1:-}" == "-u" && "\${2:-}" == alpha ]]; then printf '%s\n' "$fixture_uid"; exit 0; fi
if [[ "\${1:-}" == "alpha" ]]; then exit 0; fi
exec /usr/bin/id "\$@"
ID
cat >"$export_tmp/bin/getent" <<GETENT
#!/usr/bin/env bash
if [[ "\${1:-}" == passwd && "\${2:-}" == alpha ]]; then
  printf 'alpha:x:$fixture_uid:$fixture_gid::%s/home/alpha:/bin/bash\n' "$export_tmp"
  exit 0
fi
exec /usr/bin/getent "\$@"
GETENT
cat >"$export_tmp/bin/sudo" <<'SUDO'
#!/usr/bin/env bash
if [[ "${1:-}" == -u ]]; then shift 2; fi
if [[ "${1:-}" == env ]]; then
  shift
  while [[ "${1:-}" == *=* ]]; do shift; done
fi
exec "$@"
SUDO
cat >"$export_tmp/bin/git" <<'GIT'
#!/usr/bin/env bash
printf 'test-source\n'
GIT
cat >"$export_tmp/bin/podman" <<'PODMAN'
#!/usr/bin/env bash
case "${1:-}" in
  inspect)
    if [[ "${2:-}" == -f ]]; then printf 'true\n'; else exit 0; fi
    ;;
  container)
    # Typed subcommand form (`container inspect`) used by export-tenant.sh:
    # same answers as the legacy bare-inspect arm above.
    if [[ "${2:-}" == "inspect" ]]; then
      if [[ "${3:-}" == -f ]]; then printf 'true\n'; else exit 0; fi
    fi
    exit 0
    ;;
  exec) printf 'PGDMP-test-dump\n' ;;
  *) exit 0 ;;
esac
PODMAN
chmod +x "$export_tmp/bin"/*

export_out="$export_tmp/out"
mkdir -p "$export_out"
chmod 0700 "$export_out"

# Root must not follow a tenant-controlled final env symlink while assembling a
# credential archive. Reject it before lifecycle commands can run.
mv "$export_tmp/home/alpha/lunarwing/env/lunarwing.env" \
  "$export_tmp/home/alpha/lunarwing/env/lunarwing.env.real"
ln -s "$export_tmp/home/alpha/lunarwing/env/lunarwing.env.real" \
  "$export_tmp/home/alpha/lunarwing/env/lunarwing.env"
if PATH="$export_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
   LUNARWING_CONTAINER_RUNTIME=podman \
   LUNARWING_MIGRATE_DIR="$export_out" \
   bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce \
     >"$export_tmp/export-symlink.out" 2>&1; then
  fail "export rejects a symlinked tenant env"
else
  pass "export rejects a symlinked tenant env"
fi
rm "$export_tmp/home/alpha/lunarwing/env/lunarwing.env"
mv "$export_tmp/home/alpha/lunarwing/env/lunarwing.env.real" \
  "$export_tmp/home/alpha/lunarwing/env/lunarwing.env"

mv "$export_out" "$export_out.real"
ln -s "$export_out.real" "$export_out"
if PATH="$export_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
   LUNARWING_CONTAINER_RUNTIME=podman \
   LUNARWING_MIGRATE_DIR="$export_out" \
   bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce --no-encrypt \
      >"$export_tmp/export-output-symlink.out" 2>&1; then
  fail "export rejects a symlinked output directory"
elif ! grep -Fq 'unsafe export output path' "$export_tmp/export-output-symlink.out"; then
  fail "export rejects a symlinked output directory with the expected guard"
else
  pass "export rejects a symlinked output directory"
fi
rm "$export_out"
mv "$export_out.real" "$export_out"

if PATH="$export_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
   LUNARWING_CONTAINER_RUNTIME=podman \
   LUNARWING_MIGRATE_DIR="$export_out" \
   bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce --no-encrypt >"$export_tmp/export.out" 2>&1; then
  bundle="$(find "$export_out" -type f -name 'alpha-migrate-*.tar' -print -quit)"
  if [[ -n "$bundle" ]] && ! tar -tf "$bundle" | grep -qE '(^|/)state/darkirc(/|$)'; then
    pass "export bundle omits state/darkirc"
  else
    fail "export bundle omits state/darkirc"
  fi
  if [[ -n "$bundle" ]] && tar -xOf "$bundle" state.tar.gz 2>/dev/null | tar -tzf - 2>/dev/null | grep -qE '(^|/)state/darkirc(/|$)'; then
    fail "generic state archive contains state/darkirc"
  else
    pass "generic state archive omits state/darkirc"
  fi
else
  fail "export fixture completed"
  cat "$export_tmp/export.out"
fi

cat >"$export_tmp/bin/7z" <<'SEVENZIP'
#!/usr/bin/env bash
bundle=""
for arg in "$@"; do
  [[ "$arg" == *.7z ]] && bundle="$arg"
done
[[ -n "$bundle" ]] || exit 92
: >"$bundle"
stat -c '%a' "$bundle" >"${DARKIRC_EXPORT_TEST_WORK:?}/partial-bundle.mode"
exit 93
SEVENZIP
chmod +x "$export_tmp/bin/7z"
rm -f "$export_tmp/partial-bundle.mode" "$export_tmp/mt.log"
if PATH="$export_tmp/bin:$PATH" \
   DARKIRC_EXPORT_TEST_WORK="$export_tmp" \
   LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
   LUNARWING_CONTAINER_RUNTIME=podman \
   LUNARWING_MIGRATE_DIR="$export_out" \
   KAWARIMI_PASS='partial-archive-test-passphrase' \
   bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce \
     >"$export_tmp/export-partial.out" 2>&1; then
  fail "failed 7z export returns failure"
elif compgen -G "$export_out/alpha-migrate-*.7z" >/dev/null; then
  fail "failed 7z export removes partial final archive"
elif [[ "$(cat "$export_tmp/partial-bundle.mode" 2>/dev/null)" != 600 ]]; then
  fail "partial final archive starts owner-only"
else
  pass "failed 7z export removes owner-only partial final archive"
fi
rm -f "$export_tmp/bin/7z"

printf '[contact."legacy-peer"]\ndm_chacha_public = "public"\nmy_dm_chacha_secret = "private"\n' \
  >"$export_tmp/home/alpha/lunarwing/state/darkirc/darkirc_config.toml"
rm -f "$export_tmp/mt.log"
if PATH="$export_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
   LUNARWING_CONTAINER_RUNTIME=podman \
   LUNARWING_MIGRATE_DIR="$export_out" \
   bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce --no-encrypt \
     >"$export_tmp/export-legacy-disabled.out" 2>&1; then
  fail "disabled legacy DarkIRC contacts fail closed"
elif ! grep -Fq 'enable and explicitly adopt contacts before export' \
    "$export_tmp/export-legacy-disabled.out"; then
  fail "disabled legacy DarkIRC contacts report adoption requirement"
elif [[ -e "$export_tmp/mt.log" ]]; then
  fail "disabled legacy DarkIRC rejection occurs before lifecycle mutation"
elif ! grep -Fq 'my_dm_chacha_secret = "private"' \
    "$export_tmp/home/alpha/lunarwing/state/darkirc/darkirc_config.toml"; then
  fail "disabled legacy DarkIRC rejection preserves contacts"
else
  pass "disabled legacy DarkIRC contacts fail before lifecycle mutation"
  pass "disabled legacy DarkIRC rejection preserves contacts"
fi
rm -f "$export_tmp/home/alpha/lunarwing/state/darkirc/darkirc_config.toml"

# Exercise pending state on an enabled tenant, as required by real dispatch.
cat >"$export_tmp/ports.json" <<'JSON'
{"version":18,"tenants":{"alpha":{"enable_darkirc":true,"darkirc_scope_id":"00112233445566778899aabbccddeeff"}}}
JSON
cp "$export_tmp/ports.json" "$export_tmp/ports.before"
cat >"$export_tmp/scripts/fixture-migration-ready" <<'READY'
#!/usr/bin/env bash
printf 'checked\n' >>"$(dirname "$0")/../ready.log"
[[ "${DARKIRC_FIXTURE_MIGRATION_READY:?}" == 1 ]]
READY
chmod +x "$export_tmp/scripts/fixture-migration-ready"
mkdir -p "$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/pending"
printf 'pending-secret\n' >"$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/pending/offer.json"
pending_out="$export_tmp/pending-out"
mkdir -m 0700 "$pending_out"
pending_export() {
  local ready="$1"
  shift
  rm -f "$export_tmp/mt.log" "$export_tmp/ready.log"
  PATH="$export_tmp/bin:$PATH" \
    DARKIRC_FIXTURE_MIGRATION_READY="$ready" \
    LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
    LUNARWING_CONTAINER_RUNTIME=podman \
    LUNARWING_MIGRATE_DIR="$pending_out" \
    bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce --no-encrypt "$@"
}

for ready in 0 1; do
  cp "$export_tmp/ports.before" "$export_tmp/ports.json"
  preview="$export_tmp/preview-$ready.out"
  if ! pending_export "$ready" --dry-run >"$preview" 2>&1 \
      || ! grep -Fq 'migration-ready deferred until export' "$preview" \
      || grep -Fq 'pending-secret' "$preview"; then
    fail "preview reports deferred readiness without pending contents (ready=$ready)"
  else
    pass "preview reports deferred readiness without pending contents (ready=$ready)"
  fi
  if [[ -e "$export_tmp/mt.log" || -e "$export_tmp/ready.log" ]] \
      || ! cmp -s "$export_tmp/ports.before" "$export_tmp/ports.json" \
      || [[ -n "$(find "$pending_out" -mindepth 1 -print -quit)" ]]; then
    fail "preview leaves v18 registry untouched without dispatch or output (ready=$ready)"
  else
    pass "preview leaves v18 registry untouched without dispatch or output (ready=$ready)"
  fi
done

# A preview never enters the export boundary, even with inherited context.
if LUNARWING_MT_EXPORT_BOUNDARY_TENANT=alpha pending_export 1 --dry-run \
    >"$export_tmp/preview-inherited.out" 2>&1 && [[ ! -e "$export_tmp/mt.log" ]]; then
  pass "preview skips inherited boundary dispatch"
else
  fail "preview skips inherited boundary dispatch"
fi

assert_pending_refused() {
  local reason="$1" output="$export_tmp/export-$1.out"
  if pending_export "$2" >"$output" 2>&1 \
      || ! grep -Fq 'unsettled pending key-exchange state' "$output" \
      || [[ "$(cat "$export_tmp/mt.log" 2>/dev/null)" != 'darkirc-contact migration-ready alpha' ]] \
      || [[ -n "$(find "$pending_out" -mindepth 1 -print -quit)" ]]; then
    fail "$reason helper blocks export before lifecycle operations"
  else
    pass "$reason helper blocks export before lifecycle operations"
  fi
}
assert_pending_refused rejecting 0
assert_file_contains "enabled tenant reaches the rejecting helper" "$export_tmp/ready.log" checked
if jq -e '.version == 19' "$export_tmp/ports.json" >/dev/null; then
  pass "real readiness dispatch exercises the fixture registry migration"
else
  fail "real readiness dispatch exercises the fixture registry migration"
fi
mv "$export_tmp/scripts/fixture-migration-ready" "$export_tmp/ready.disabled"
assert_pending_refused unavailable 1
mv "$export_tmp/ready.disabled" "$export_tmp/scripts/fixture-migration-ready"

# WI#1111: a pending record the key manager proves settled must NOT wedge the
# export. This is the boundary the shell previously refused outright, which left
# every Stage-A-completed tenant unexportable while the helper accepted it.
if pending_export 1 >"$export_tmp/export-pending-settled.out" 2>&1; then
  pass "export proceeds when the key manager proves pending state settled"
else
  fail "export proceeds when the key manager proves pending state settled"
  cat "$export_tmp/export-pending-settled.out"
fi
assert_file_contains "enabled tenant reaches the accepting helper" "$export_tmp/ready.log" checked
assert_file_contains "real export validates the inherited boundary" \
  "$export_tmp/mt.log" "validate-migration-export-boundary alpha"
bundle="$(find "$pending_out" -name 'alpha-migrate-*.tar' -print -quit)"
if [[ -n "$bundle" ]] && tar -tf "$bundle" ./darkirc-contacts-v1.json >/dev/null \
    && tar -xOf "$bundle" ./state.tar.gz | tar -tzf - >"$export_tmp/state.list" \
    && ! grep -Eq '(^|/)darkirc(/|$)' "$export_tmp/state.list"; then
  pass "settled export carries the typed manifest and excludes generic DarkIRC state"
else
  fail "settled export carries the typed manifest and excludes generic DarkIRC state"
fi
if grep -Fq 'pending-secret' "$export_tmp/export-pending-settled.out"; then
  fail "pending record contents never reach export output"
else
  pass "pending record contents never reach export output"
fi

rm -rf "$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/pending"
mkdir -p "$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange"
printf 'staged-secret-state\n' >"$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/darkirc-contacts-v1.staged.json"
rm -f "$export_tmp/mt.log"
if PATH="$export_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
   LUNARWING_CONTAINER_RUNTIME=podman \
   LUNARWING_MIGRATE_DIR="$export_out" \
   bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce >"$export_tmp/export-staged.out" 2>&1; then
  fail "export rejects staged DarkIRC migration state"
else
  pass "export rejects staged DarkIRC migration state"
fi
if [[ ! -e "$export_tmp/mt.log" ]]; then
  pass "staged-state rejection occurs before lifecycle mutation"
else
  fail "staged-state rejection occurs before lifecycle mutation"
fi
rm -f "$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/darkirc-contacts-v1.staged.json"

printf 'interrupted-export\n' \
  >"$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/darkirc-contacts-v1.json.next"
rm -f "$export_tmp/mt.log"
if PATH="$export_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
   LUNARWING_CONTAINER_RUNTIME=podman \
   LUNARWING_MIGRATE_DIR="$export_out" \
   bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce \
     >"$export_tmp/export-candidate.out" 2>&1; then
  fail "export rejects interrupted DarkIRC migration export"
else
  pass "export rejects interrupted DarkIRC migration export"
fi
if [[ ! -e "$export_tmp/mt.log" ]]; then
  pass "interrupted-export rejection occurs before lifecycle mutation"
else
  fail "interrupted-export rejection occurs before lifecycle mutation"
fi
rm -f "$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/darkirc-contacts-v1.json.next"

cat >"$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/ledger.json" <<'LEDGER'
{
  "schema": "lunarwing.darkirc-ledger/v1",
  "scope_id": "00112233445566778899aabbccddeeff",
  "contacts": {"alice": {"state": "VerificationOverdue"}}
}
LEDGER
rm -f "$export_tmp/mt.log"
if PATH="$export_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
   LUNARWING_CONTAINER_RUNTIME=podman \
   LUNARWING_MIGRATE_DIR="$export_out" \
   bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce >"$export_tmp/export-ledger.out" 2>&1; then
  fail "export rejects unresolved DarkIRC ledger state"
else
  pass "export rejects unresolved DarkIRC ledger state"
fi
if [[ ! -e "$export_tmp/mt.log" ]]; then
  pass "ledger rejection occurs before lifecycle mutation"
else
  fail "ledger rejection occurs before lifecycle mutation"
fi

# WI#1111 note 30812: the shell layer used to exercise only four of the seven
# deferred states. LocallyActivated, VerificationOverdue and RolledBack are
# refused by validate_ledger but were never checked here, so a shell-only drift
# that admitted one of them would have gone unnoticed until a bundle carried an
# unfinished activation, verification, or rollback decision. Exercise the full
# deferred set, and assert the rejection happens before any lifecycle mutation.
# LocallyActivated left this list when Stage B landed: a health-confirmed
# activation is settled. PeerVerified left it when Stage C landed: an attested
# round trip is settled too. RolledBack, VerificationOverdue and
# VerificationFailed stay, because each is an unfinished decision the operator
# must retry, cancel or retire.
for rejected_state in VerificationOverdue VerificationFailed \
                     RolledBack Expired Cancelled Revoked; do
  cat >"$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/ledger.json" <<LEDGER
{
  "schema": "lunarwing.darkirc-ledger/v1",
  "scope_id": "00112233445566778899aabbccddeeff",
  "contacts": {"alice": {"state": "$rejected_state"}}
}
LEDGER
  rm -f "$export_tmp/mt.log"
  # BIO-1: a non-zero exit alone proves nothing here. With no passphrase
  # supplied, an export that skipped the ledger preflight entirely would still
  # fail further along, so requiring only failure let an omitted ledger check
  # pass. Require the refusal this preflight actually emits.
  if PATH="$export_tmp/bin:$PATH" \
     LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
     LUNARWING_CONTAINER_RUNTIME=podman \
     LUNARWING_MIGRATE_DIR="$export_out" \
     bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce \
       >"$export_tmp/export-rejected.out" 2>&1 \
     || ! grep -Fq 'unresolved or invalid state' "$export_tmp/export-rejected.out"; then
    fail "export rejects $rejected_state ledger state at the ledger preflight"
  else
    pass "export rejects $rejected_state ledger state at the ledger preflight"
  fi
  if [[ -e "$export_tmp/mt.log" ]]; then
    fail "$rejected_state rejection occurs before lifecycle mutation"
  else
    pass "$rejected_state rejection occurs before lifecycle mutation"
  fi
  rm -f "$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/ledger.json"
done

# The converse of the loop above: every state the Rust vocabulary declares
# settled must clear this preflight. A shell that refused a settled state would
# wedge completed tenants while every deferred check above still passed.
for settled_state in legacy-active legacy-noncompliant Installed LocallyActivated \
                     PeerVerified; do
  cat >"$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/ledger.json" <<LEDGER
{
  "schema": "lunarwing.darkirc-ledger/v1",
  "scope_id": "00112233445566778899aabbccddeeff",
  "contacts": {"alice": {"state": "$settled_state"}}
}
LEDGER
  PATH="$export_tmp/bin:$PATH" \
    LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
    LUNARWING_CONTAINER_RUNTIME=podman \
    LUNARWING_MIGRATE_DIR="$export_out" \
    bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce \
      >"$export_tmp/export-settled.out" 2>&1 || true
  # Paired with the refusal message above: the rejected arm requires it, this
  # arm requires its absence, so an omitted preflight fails the rejected arm
  # instead of passing both.
  if grep -Fq 'unresolved or invalid state' "$export_tmp/export-settled.out"; then
    fail "settled $settled_state ledger clears the unresolved-ledger preflight"
  else
    pass "settled $settled_state ledger clears the unresolved-ledger preflight"
  fi
  rm -f "$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/ledger.json"
done
# WI#1278 BJY-1: a settled state name is not a settled contact. Stage B and
# Stage C both record an outstanding decision in the shared intent columns
# (activation_deadline, rollback_tx_id, rollback_contact_toml_hash) while the
# state name stays settled, so the shell state preflight cannot see it. The
# authoritative refusal is the Rust layer (ledger_contact_permits_migration),
# which is why the Rust regression builds exactly this shape and asserts the
# refusal. Pin the layer boundary here so a shell change that tried to re-derive
# the verdict from the state name alone would fail instead of silently passing.
echo "=== settled state names with outstanding intent columns are the Rust layer's call ==="
assert_file_contains \
  "migration classifier refuses any outstanding stage intent" \
  "$RUST_SRC" "&& !contact_has_activation_intent(contact)"
assert_file_contains \
  "migration classifier refuses a settled name carrying an intent" \
  "$RUST_SRC" "ledger_contact_state_permits_migration(&contact.state)"
assert_file_contains \
  "both Stage B and Stage C entry points share one tenant-wide guard" \
  "$RUST_SRC" "any(contact_has_stage_intent)"
intent_guard_uses="$(grep -c 'any(contact_has_stage_intent)' "$RUST_SRC" || true)"
if [[ "$intent_guard_uses" == 2 ]]; then
  pass "begin_activation and begin_verification both apply the shared guard"
else
  fail "begin_activation and begin_verification both apply the shared guard"
  printf '        found %s uses, expected 2\n' "$intent_guard_uses"
fi

# WI#1278 BJY-1: an outstanding intent commits a bounded rollback snapshot, and
# a snapshot must never reach a bundle. The shell refuses any non-empty
# rollback directory before any lifecycle mutation, which is what keeps the
# protected snapshot out of the generic archive.
echo "=== a retained rollback snapshot blocks export before lifecycle mutation ==="
rollback_dir="$export_tmp/home/alpha/lunarwing/state/darkirc/key-exchange/rollback"
mkdir -p "$rollback_dir"
printf 'protected-snapshot\n' >"$rollback_dir/0123456789abcdef0123456789abcdef.toml"
rm -f "$export_tmp/mt.log"
if PATH="$export_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$export_tmp/ports.json" \
   LUNARWING_CONTAINER_RUNTIME=podman \
   LUNARWING_MIGRATE_DIR="$export_out" \
   bash "$export_tmp/scripts/export-tenant.sh" alpha --no-quiesce \
     >"$export_tmp/export-rollback.out" 2>&1; then
  fail "export rejects a retained rollback snapshot"
else
  pass "export rejects a retained rollback snapshot"
fi
if grep -Fq 'rollback state' "$export_tmp/export-rollback.out" \
    && ! grep -Fq 'protected-snapshot' "$export_tmp/export-rollback.out"; then
  pass "rollback rejection names the state without printing the snapshot"
else
  fail "rollback rejection names the state without printing the snapshot"
fi
if [[ ! -e "$export_tmp/mt.log" ]]; then
  pass "rollback rejection occurs before lifecycle mutation"
else
  fail "rollback rejection occurs before lifecycle mutation"
fi
rm -rf "$rollback_dir"

rm -rf "$export_tmp"

echo "=== structured DarkIRC import is contact-only and same-scope ==="
structured_tmp="$(mktemp -d)"
STRUCTURED_FIXTURE_UID="$(id -u)"
export STRUCTURED_FIXTURE_UID
mkdir -p "$structured_tmp/scripts" "$structured_tmp/bin" \
  "$structured_tmp/home/alpha/lunarwing/env" \
  "$structured_tmp/home/alpha/lunarwing/state"
chmod 0700 "$structured_tmp/home/alpha/lunarwing" \
  "$structured_tmp/home/alpha/lunarwing/env" \
  "$structured_tmp/home/alpha/lunarwing/state"
cp "$IMPORT_SRC" "$structured_tmp/scripts/import-tenant.sh"
cp "$IC_DIR/scripts/kawarimi-volumes.sh" "$structured_tmp/scripts/"
chmod +x "$structured_tmp/scripts/import-tenant.sh"
cat >"$structured_tmp/scripts/lunarwing-mt-admin.sh" <<'MT'
#!/usr/bin/env bash
# Contract markers intentionally mirror the real dispatch names.
case "${1:-}" in
  restore-tenant) ;;
  owner-scopes) ;;
  darkirc-scope-id) ;;
  stage-migration) ;;
  import-migration) ;;
  writers-active)
    # FL-5: a precondition-failure mode that exits 1 exactly like "stopped"
    # but carries no stdout state word (the real arm's die() shape).
    if [[ "${STRUCTURED_WRITERS_ERROR:-}" == 1 ]]; then
      printf 'error: must be root\n' >&2
      exit 1
    fi
    if [[ -e "${STRUCTURED_TEST_WORK:?}/writers-active" ]]; then
      printf 'active\n'
      exit 0
    fi
    printf 'stopped\n'
    exit 1
    ;;
  add-tenant) exit 97 ;;
esac
printf '%s\n' "$*" >> "${STRUCTURED_TEST_WORK:?}/mt.log"
if [[ "${1:-}" == darkirc-contact && "${2:-}" == validate-migration ]]; then
  : >"${STRUCTURED_TEST_WORK:?}/helper-install-attempted"
  cat >/dev/null
  printf '{"scope_id":"00112233445566778899aabbccddeeff"}\n'
  exit 0
fi
if [[ "${1:-}" == darkirc-contact && "${2:-}" == restore-migration ]]; then
  cat >/dev/null
  exit 0
fi
case "${1:-}" in
  restore-tenant|owner-scopes|darkirc-contact) exit 0 ;;
  *) exit 0 ;;
esac
MT
cat >"$structured_tmp/scripts/lunarwing-weechat-preflight.sh" <<'PREFLIGHT'
#!/usr/bin/env bash
exit 0
PREFLIGHT
chmod +x "$structured_tmp/scripts/lunarwing-mt-admin.sh" "$structured_tmp/scripts/lunarwing-weechat-preflight.sh"
cat >"$structured_tmp/bin/id" <<'ID'
#!/usr/bin/env bash
if [[ "${1:-}" == -u && $# -eq 1 ]]; then
  if [[ "${FAKE_TENANT_SUDO:-}" == 1 ]]; then
    printf '%s\n' "${STRUCTURED_FIXTURE_UID:?}"
  else
    printf '0\n'
  fi
elif [[ "${1:-}" == -u && "${2:-}" == alpha ]]; then
  printf '%s\n' "${STRUCTURED_FIXTURE_UID:?}"
elif [[ "${1:-}" == -u && "${2:-}" == -- && "${3:-}" == fixture-operator ]]; then
  printf '4242\n'
else
  exec /usr/bin/id "$@"
fi
ID
chmod +x "$structured_tmp/bin/id"
cat >"$structured_tmp/bin/getent" <<GETENT
#!/usr/bin/env bash
if [[ "\${1:-}" == passwd && "\${2:-}" == alpha ]]; then
  printf 'alpha:x:1000:1000::%s/home/alpha:/bin/bash\n' "$structured_tmp"
else
  exit 2
fi
GETENT
chmod +x "$structured_tmp/bin/getent"
cat >"$structured_tmp/bin/sudo" <<'SUDO'
#!/usr/bin/env bash
if [[ "${1:-}" == -u ]]; then shift 2; fi
exec env FAKE_TENANT_SUDO=1 "$@"
SUDO
chmod +x "$structured_tmp/bin/sudo"
printf 'GATEWAY_AUTH_TOKEN=fixture\n' >"$structured_tmp/home/alpha/lunarwing/env/lunarwing.env"
printf 'XMPP_JID=alpha@example.invalid\n' >"$structured_tmp/home/alpha/lunarwing/env/xmpp-bridge.env"
chmod 0600 "$structured_tmp/home/alpha/lunarwing/env/"*.env
printf '{"tenants":{}}\n' >"$structured_tmp/ports.json"
cat >"$structured_tmp/bundle-src-meta" <<'META'
tenant=alpha
source_version=test
db_backend=postgres
darkirc_enabled=true
darkirc_scope_id=00112233445566778899aabbccddeeff
darkirc_migration=true
source_quiesced=true
META
printf 'PGDMP-test\n' >"$structured_tmp/bundle-src-db.dump"
printf 'SECRETS_MASTER_KEY=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n' >"$structured_tmp/bundle-src-env"
cat >"$structured_tmp/bundle-src-manifest" <<'JSON'
{
  "schema": "darkirc-contacts-v1",
  "scope_id": "00112233445566778899aabbccddeeff",
  "generator_profile": "legacy-unmanaged",
  "contacts_toml": "[contact.\"alice\"]\ndm_chacha_public = \"peer\"\nmy_dm_chacha_secret = \"private\"\n",
  "contacts_hash": "sha256:test",
  "ledger": {"schema":"lunarwing.darkirc-ledger/v1","scope_id":"00112233445566778899aabbccddeeff","contacts":{}},
  "ledger_hash": "sha256:test"
}
JSON
chmod 600 "$structured_tmp/bundle-src-manifest"
mkdir -p "$structured_tmp/bundle-src"
mv "$structured_tmp/bundle-src-meta" "$structured_tmp/bundle-src/meta.txt"
mv "$structured_tmp/bundle-src-db.dump" "$structured_tmp/bundle-src/db.dump"
mv "$structured_tmp/bundle-src-env" "$structured_tmp/bundle-src/manifest-lunarwing.env"
mv "$structured_tmp/bundle-src-manifest" "$structured_tmp/bundle-src/darkirc-contacts-v1.json"
tar cf "$structured_tmp/structured.tar" -C "$structured_tmp/bundle-src" .
chmod 0600 "$structured_tmp/structured.tar"

structured_output="$(
  PATH="$structured_tmp/bin:$PATH" \
  LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
  STRUCTURED_TEST_WORK="$structured_tmp" \
  bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" --dry-run --yes --old-stopped 2>&1
)" || {
  printf '%s\n' "$structured_output"
  fail "structured DarkIRC import dry-run succeeds"
}
assert_contains "structured import preserves source scope" "$structured_output" "--darkirc-scope-id 00112233445566778899aabbccddeeff"
assert_contains "structured import restores manifest under one lock" "$structured_output" "restore-migration alpha < darkirc-contacts-v1.json"
assert_contains "structured dry-run reports deferred typed validation" "$structured_output" "would typed-validate darkirc-contacts-v1.json"
if [[ -e "$structured_tmp/helper-install-attempted" ]]; then
  fail "structured import dry-run does not install or build the DarkIRC helper"
else
  pass "structured import dry-run does not install or build the DarkIRC helper"
fi

structured_passphrase="structured-darkirc-test-passphrase"
(
  cd "$structured_tmp/bundle-src"
  { printf '%s\n%s\n' "$structured_passphrase" "$structured_passphrase"; } \
    | 7z a -t7z -mhe=on -p "$structured_tmp/structured.7z" ./* >/dev/null
)
chmod 0600 "$structured_tmp/structured.7z"
encrypted_structured_output="$(
  PATH="$structured_tmp/bin:$PATH" \
  LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
  STRUCTURED_TEST_WORK="$structured_tmp" \
  KAWARIMI_PASS="$structured_passphrase" \
  bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.7z" \
    --dry-run --yes --old-stopped 2>&1
)" || {
  printf '%s\n' "$encrypted_structured_output"
  fail "encrypted structured DarkIRC import dry-run succeeds"
}
assert_contains "encrypted structured import preserves source scope" \
  "$encrypted_structured_output" "--darkirc-scope-id 00112233445566778899aabbccddeeff"
assert_contains "encrypted structured import keeps manifest out of extraction" \
  "$encrypted_structured_output" "restore-migration alpha < darkirc-contacts-v1.json"

cp "$structured_tmp/structured.tar" "$structured_tmp/unsafe-mode.tar"
chmod 0644 "$structured_tmp/unsafe-mode.tar"
if PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/unsafe-mode.tar" \
     --dry-run --yes --old-stopped >"$structured_tmp/unsafe-mode.out" 2>&1; then
  fail "import rejects group/world-readable bundle source"
elif ! grep -Fq 'inaccessible to group or others' "$structured_tmp/unsafe-mode.out"; then
  fail "unsafe bundle mode is rejected before archive processing"
else
  pass "import rejects group/world-readable bundle source before archive processing"
fi

cat >"$structured_tmp/bin/stat" <<'STAT'
#!/usr/bin/env bash
if [[ "${1:-}" == -Lc && "${2:-}" == %u && "${3:-}" == /proc/self/fd/* ]]; then
  printf '4242\n'
  exit 0
fi
exec /usr/bin/stat "$@"
STAT
chmod +x "$structured_tmp/bin/stat"
if SUDO_UID=4242 SUDO_USER=fixture-operator \
   PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" \
     --dry-run --yes --old-stopped >"$structured_tmp/sudo-owner.out" 2>&1; then
  pass "import accepts bundle owned by validated invoking SUDO_UID"
else
  fail "import accepts bundle owned by validated invoking SUDO_UID"
fi

cat >"$structured_tmp/bin/stat" <<'STAT'
#!/usr/bin/env bash
if [[ "${1:-}" == -Lc && "${2:-}" == %u && "${3:-}" == /proc/self/fd/* ]]; then
  printf '65534\n'
  exit 0
fi
exec /usr/bin/stat "$@"
STAT
chmod +x "$structured_tmp/bin/stat"
if PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" \
     --dry-run --yes --old-stopped >"$structured_tmp/unsafe-owner.out" 2>&1; then
  fail "import rejects bundle source owned by another user"
elif ! grep -Fq 'owner-controlled' "$structured_tmp/unsafe-owner.out"; then
  fail "unsafe bundle owner is rejected before archive processing"
else
  pass "import rejects unsafe bundle owner before archive processing"
fi
rm -f "$structured_tmp/bin/stat"

cat >"$structured_tmp/ports.json" <<'JSON'
{"tenants":{"alpha":{"enable_darkirc":true,"darkirc_scope_id":"00112233445566778899aabbccddeeff"}}}
JSON
mkdir -p "$KAWARIMI_IMPORT_STAGE_ROOT/resume"
chmod 0700 "$KAWARIMI_IMPORT_STAGE_ROOT/resume"
structured_digest="$(sha256sum "$structured_tmp/structured.tar" | cut -d' ' -f1)"
cat >"$KAWARIMI_IMPORT_STAGE_ROOT/resume/alpha" <<MARKER
schema=lunarwing.kawarimi-resume/v1
tenant=alpha
scope_id=00112233445566778899aabbccddeeff
bundle_sha256=$structured_digest
MARKER
chmod 0600 "$KAWARIMI_IMPORT_STAGE_ROOT/resume/alpha"
resume_output="$(
  PATH="$structured_tmp/bin:$PATH" \
  LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
  STRUCTURED_TEST_WORK="$structured_tmp" \
  bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" \
    --dry-run --yes --old-stopped --resume 2>&1
)" || {
  printf '%s\n' "$resume_output"
  fail "matching interrupted DarkIRC import can resume"
}
assert_contains "resume accepts exact existing DarkIRC scope" \
  "$resume_output" "resuming interrupted DarkIRC import"
assert_contains "resume uses one restore transaction" \
  "$resume_output" "restore-migration alpha < darkirc-contacts-v1.json"

touch "$structured_tmp/writers-active"
if PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" \
     --dry-run --yes --old-stopped --resume >"$structured_tmp/active-resume.out" 2>&1; then
  fail "resume rejects partial tenant with active writers"
  cat "$structured_tmp/active-resume.out"
else
  pass "resume rejects partial tenant with active writers"
fi
rm -f "$structured_tmp/writers-active"

# FL-5 (WI#393): a writers-active precondition failure exits 1 exactly like
# "stopped" but carries no stdout state word. --resume must refuse it as
# unverifiable — never read the shared exit code as a quiesced tenant.
if PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   STRUCTURED_WRITERS_ERROR=1 \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" \
     --dry-run --yes --old-stopped --resume >"$structured_tmp/error-resume.out" 2>&1; then
  fail "resume reads a writers-active precondition error as stopped (FL-5)"
  cat "$structured_tmp/error-resume.out"
else
  pass "resume refuses a writers-active precondition error (FL-5)"
fi
assert_contains "resume names the unverifiable writer state (FL-5)" \
  "$(cat "$structured_tmp/error-resume.out")" "cannot verify stopped writers"
# GR-2: the refusal must carry the arm's stderr cause, not a bare rc.
assert_contains "resume refusal carries the writers-active stderr cause (GR-2)" \
  "$(cat "$structured_tmp/error-resume.out")" "must be root"

: >"$structured_tmp/mt.log"
if PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" \
     --yes --old-stopped --resume >"$structured_tmp/resume-live.out" 2>&1; then
  if grep -Fq 'add-tenant' "$structured_tmp/mt.log"; then
    fail "non-dry-run resume called add-tenant"
  elif ! grep -Fq 'darkirc-contact restore-migration alpha' "$structured_tmp/mt.log"; then
    fail "non-dry-run resume did not reach restore-migration"
  else
    pass "non-dry-run resume skips add-tenant and reaches restore-migration"
  fi
else
  fail "non-dry-run matching partial import resumes"
  cat "$structured_tmp/resume-live.out"
fi

if PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" \
     --dry-run --yes --old-stopped --resume >"$structured_tmp/no-marker.out" 2>&1; then
  fail "resume rejects matching tenant without trusted partial marker"
else
  pass "resume rejects matching tenant without trusted partial marker"
fi

# Recreate marker for mismatch rejection after successful resume cleared it.
cat >"$KAWARIMI_IMPORT_STAGE_ROOT/resume/alpha" <<MARKER
schema=lunarwing.kawarimi-resume/v1
tenant=alpha
scope_id=00112233445566778899aabbccddeeff
bundle_sha256=$structured_digest
MARKER
chmod 0600 "$KAWARIMI_IMPORT_STAGE_ROOT/resume/alpha"
cat >"$structured_tmp/ports.json" <<'JSON'
{"tenants":{"alpha":{"enable_darkirc":true,"darkirc_scope_id":"ffeeddccbbaa99887766554433221100"}}}
JSON
if PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" \
     --dry-run --yes --old-stopped --resume >"$structured_tmp/wrong-resume.out" 2>&1; then
  fail "resume rejects existing tenant with different DarkIRC scope"
else
  pass "resume rejects mismatched existing DarkIRC scope"
fi
printf '{"tenants":{}}\n' >"$structured_tmp/ports.json"

rm -f "$structured_tmp/mt.log"
if PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" --dry-run --yes >"$structured_tmp/not-stopped.out" 2>&1; then
  fail "DarkIRC scope import requires --old-stopped"
else
  pass "DarkIRC scope import requires --old-stopped"
fi
if [[ ! -e "$structured_tmp/mt.log" ]]; then
  pass "old-source gate occurs before mt-admin mutation"
else
  fail "old-source gate occurs before mt-admin mutation"
fi

rm -f "$structured_tmp/mt.log"
if PATH="$structured_tmp/bin:$PATH" \
   LUNARWING_PORTS_REGISTRY="$structured_tmp/ports.json" \
   STRUCTURED_TEST_WORK="$structured_tmp" \
   bash "$structured_tmp/scripts/import-tenant.sh" "$structured_tmp/structured.tar" --dry-run --yes --name beta >"$structured_tmp/clone.out" 2>&1; then
  fail "structured DarkIRC clone is rejected"
else
  pass "structured DarkIRC clone is rejected"
fi
if [[ ! -e "$structured_tmp/mt.log" ]]; then
  pass "structured DarkIRC clone rejection occurs before mt-admin mutation"
else
  fail "structured DarkIRC clone rejection occurs before mt-admin mutation"
fi
rm -rf "$structured_tmp"

echo "=== result ==="
if [[ "$failures" -eq 0 ]]; then
  echo "ALL TESTS PASSED"
else
  echo "$failures TEST(S) FAILED"
fi
exit "$((failures > 0))"
