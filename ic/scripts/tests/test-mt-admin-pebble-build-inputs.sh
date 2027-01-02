#!/usr/bin/env bash
# No images are built: exercise all mt-admin Pebble build entry points and pins.
# shellcheck disable=SC1091,SC2034 # sourced mt-admin and fixture globals
set -euo pipefail
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
MT_ADMIN="$SCRIPT_DIR/../lunarwing-mt-admin.sh"
# shellcheck source=tests/lib/harness-state.sh
source "$SCRIPT_DIR/lib/harness-state.sh"
# shellcheck source=../lunarwing-mt-admin.sh
source "$MT_ADMIN"
ensure_container_runtime() { :; }
say() { :; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

dockerfile="$LUNARWING_ROOT/pebble4lunarwing/Dockerfile"
default_digest="$(sed -n 's/^ARG PEBBLE_LOCK_SHA256=//p' "$dockerfile")"
actual_digest="$(sha256sum "$LUNARWING_ROOT/pebble4lunarwing/upstream/Cargo.lock" | cut -d' ' -f1)"
[[ "$default_digest" == "$actual_digest" ]] || fail 'reviewed default does not match committed lock'

built_tag=""
expected_root="$LUNARWING_ROOT"
expected_archive=false
expected_lane=pebble4lunarwing
archived_dockerfile=""
build_log=""
build_should_fail=false
capture_container_cmd() {
  case "$1" in
    build)
      shift
      effective_digest="$default_digest"
      effective_toolchains=false
      effective_revision=""
      used_dockerfile=""
      built_tag=""
      build_context=""
      while [[ $# -gt 1 ]]; do
        case "$1" in
          --build-arg)
            case "$2" in
              PEBBLE_LOCK_SHA256=*) effective_digest="${2#*=}" ;;
              WITH_TOOLCHAINS=*) effective_toolchains="${2#*=}" ;;
              SOURCE_REVISION=*) effective_revision="${2#*=}" ;;
            esac
            shift 2 ;;
          -f) used_dockerfile="$2"; shift 2 ;;
          -t) built_tag="$2"; shift 2 ;;
          *) shift ;;
        esac
      done
      if [[ "$expected_archive" == true && "$expected_lane" == kimicode4lunarwing ]]; then
        [[ -z "$used_dockerfile" && "$1" == "$archive_parent"/lw-worker-source.*/kimicode4lunarwing ]] \
          || fail "tenant Kimi build did not use a private archived lane context: $1"
        archived_dockerfile="$(<"$1/Dockerfile")"
      elif [[ "$expected_archive" == true ]]; then
        [[ "$used_dockerfile" == "$1/pebble4lunarwing/Dockerfile" \
          && "$1" != "$tenant_root" && "$1" == "$archive_parent"/lw-worker-source.* ]] \
          || fail "tenant build did not use a private archived context: $1"
        archived_dockerfile="$(<"$used_dockerfile")"
      else
        [[ "$used_dockerfile" == "$expected_root/pebble4lunarwing/Dockerfile" && "$1" == "$expected_root" ]] \
          || fail "wrong Dockerfile or context for source root $expected_root"
      fi
      build_context="$1"
      [[ -z "$build_log" ]] || printf '%s\n' "$build_context" >>"$build_log"
      [[ "$build_should_fail" != true ]] || return 1
      ;;
    tag) printf 'tag %s %s\n' "$2" "$3" >>"$smoke_trace" ;;
    rmi) printf 'rmi %s\n' "$2" >>"$smoke_trace" ;;
    *) fail "unexpected container command: $1" ;;
  esac
}
docker() { capture_container_cmd "$@"; }
podman() { capture_container_cmd "$@"; }

# WI#1089: every build must smoke-check the task container's ssh client.
# WI#334: fat builds additionally check the toolchain anchors before promotion.
smoke_should_fail=false
ssh_smoke_should_fail=false
smoke_trace="$(mktemp)"
trap 'rm -f "$smoke_trace"' EXIT
mt_admin_smoke_stub() {
  local mode="${1:-}"
  printf '%s %s\n' "$mode" "${2:-}" >>"$smoke_trace"
  [[ "${CONTAINER_RT:-}" == "$build_runtime" ]] || fail 'smoke used a different container runtime'
  [[ "$mode" == ssh || "$mode" == image ]] || fail 'wrong smoke invocation'
  if [[ "$mode" == ssh && "$ssh_smoke_should_fail" == true ]]; then
    return 1
  fi
  if [[ "$mode" == image && "$smoke_should_fail" == true ]]; then
    return 1
  fi
  return 0
}
export LUNARWING_PEBBLE_TOOLCHAIN_SMOKE=mt_admin_smoke_stub

output_tag=lunarwing-worker-pebble:latest
candidate_tag="${output_tag}-candidate-$$"
for CONTAINER_RT in docker podman; do
  build_runtime="$CONTAINER_RT"
  for profile in false true; do
    for no_cache in false true; do
      : >"$smoke_trace"
      build_pebble_worker "$no_cache" "$profile"
      [[ "$effective_digest" == "$actual_digest" ]] || fail "$CONTAINER_RT missing effective digest"
      [[ "$effective_toolchains" == "$profile" ]] || fail "$CONTAINER_RT wrong toolchain profile"
      [[ "$built_tag" == "$candidate_tag" ]] || fail "$CONTAINER_RT built '$built_tag' instead of the candidate"
      expected_trace=("ssh $candidate_tag")
      if [[ "$profile" == true ]]; then
        expected_trace+=("image $candidate_tag")
      fi
      expected_trace+=("tag $candidate_tag $output_tag" "rmi $candidate_tag")
      [[ "$(<"$smoke_trace")" == "$(printf '%s\n' "${expected_trace[@]}")" ]] \
        || fail "$CONTAINER_RT wrong smoke and promotion sequence: $(<"$smoke_trace")"
    done
  done
done

# Read the trace after the subshell exits so a premature promotion is visible.
smoke_should_fail=true
: >"$smoke_trace"
if ( build_pebble_worker false true ); then
  fail 'fat build survived a failing toolchain smoke check'
fi
[[ "$(<"$smoke_trace")" == "$(printf '%s\n' "ssh $candidate_tag" "image $candidate_tag")" ]] \
  || fail "fat build did not stop at the failed toolchain probe: $(<"$smoke_trace")"
smoke_should_fail=false

ssh_smoke_should_fail=true
for profile in false true; do
  : >"$smoke_trace"
  if ( build_pebble_worker false "$profile" ); then
    fail "build (with toolchains: $profile) survived a failing ssh smoke check"
  fi
  [[ "$(<"$smoke_trace")" == "ssh $candidate_tag" ]] \
    || fail "build (with toolchains: $profile) did not stop at the failed ssh probe: $(<"$smoke_trace")"
done
ssh_smoke_should_fail=false

# WI#539: tenant revisions select the image, but only operator-archived bytes build.
fixture_dir="$(mktemp -d)"
trap 'rm -f "$smoke_trace"; rm -rf "$fixture_dir"' EXIT
harness_isolate_mt_state "$fixture_dir"
git_fixture() { git -C "$1" -c user.name=fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false "${@:2}"; }
reviewed_root="$LUNARWING_ROOT"
make_worker_checkout() {
  mkdir -p "$1/pebble4lunarwing/upstream" "$1/kimicode4lunarwing"
  # The older release ancestor predates the WI#1346 Go bump.
  cat >"$1/pebble4lunarwing/Dockerfile" <<'EOF'
FROM scratch
    -fsSLo /tmp/go.tgz "https://go.dev/dl/go1.24.3.linux-${ARCH}.tar.gz"; \
EOF
  printf 'FROM scratch\nLABEL lane=kimi\n' >"$1/kimicode4lunarwing/Dockerfile"
  cp "$reviewed_root/pebble4lunarwing/upstream/Cargo.lock" "$1/pebble4lunarwing/upstream/Cargo.lock"
  git_fixture "$1" init -q
  git_fixture "$1" add -A
  git_fixture "$1" commit -qm fixture
}
operator_root="$fixture_dir/operator"
tenant_root="$fixture_dir/tenant"
archive_parent="$fixture_dir/archives"
build_log="$fixture_dir/build-contexts"
mkdir -p "$archive_parent"
: >"$build_log"
make_worker_checkout "$operator_root"
git -C "$operator_root" branch -M main
base_head="$(git -C "$operator_root" rev-parse HEAD)"
git clone -q "$operator_root" "$tenant_root"
git -C "$tenant_root" checkout -q -B release
cp "$dockerfile" "$tenant_root/pebble4lunarwing/Dockerfile"
git_fixture "$tenant_root" commit -qam tenant
tenant_head="$(git -C "$tenant_root" rev-parse HEAD)"
git -C "$operator_root" fetch -q "$tenant_root" HEAD
git -C "$operator_root" merge -q --ff-only "$tenant_head"
git -C "$operator_root" update-ref refs/remotes/origin/release "$tenant_head"
printf 'operator edit\n' >>"$operator_root/pebble4lunarwing/Dockerfile"

build_count() { wc -l <"$build_log"; }
assert_build_refusal() {  # <label> <required diagnostic> [explicit release ref] [selected commit] [with toolchains]
  local label="$1" diagnostic="$2" release_ref="${3:-}" selected_commit="${4:-}" with_toolchains="${5:-false}" before
  before="$(build_count)"
  if (build_pebble_worker false "$with_toolchains" "$tenant_root" "$release_ref" "$selected_commit") >"$fixture_dir/$label.log" 2>&1; then
    fail "$label was accepted"
  fi
  grep -Fq -- "$diagnostic" "$fixture_dir/$label.log" \
    || fail "$label did not report '$diagnostic': $(cat "$fixture_dir/$label.log")"
  [[ "$(build_count)" == "$before" ]] || fail "$label reached the container builder"
}

export LUNARWING_WORKER_BUILD_TMPDIR="$archive_parent"
LUNARWING_ROOT="$operator_root"
expected_archive=true
build_pebble_worker false false "$tenant_root"
[[ "$effective_revision" == "$tenant_head" ]] \
  || fail "tenant build stamp '$effective_revision' is not the tenant clone HEAD $tenant_head"
expected_dockerfile="$(git -C "$tenant_root" show HEAD:pebble4lunarwing/Dockerfile)"
[[ "$archived_dockerfile" == "$expected_dockerfile" ]] \
  || fail 'builder received working-tree bytes instead of the committed Dockerfile'
[[ ! -e "$build_context" ]] || fail "archived build context was not removed: $build_context"

# Default provenance comes only from the operator. A detached operator HEAD does
# not select an exact commit for build-tenant/build-all: older ancestors remain valid.
git -C "$operator_root" checkout -q --detach main
git -C "$tenant_root" checkout -q --detach "$tenant_head"
build_pebble_worker false false "$tenant_root"
[[ "$effective_revision" == "$tenant_head" ]] \
  || fail 'detached operator/tenant HEADs did not use the exact operator commit'
git -C "$tenant_root" checkout -q --detach "$base_head"
build_pebble_worker false false "$tenant_root"
[[ "$effective_revision" == "$base_head" ]] \
  || fail 'a detached operator checkout rejected an older release ancestor'

mkdir -p "$tenant_root/ic" "$fixture_dir/tenant-env"
BUILD_LOCK="$fixture_dir/build.lock"
_ensure_marker_dir() { :; }
_reset_build_stage_file() { :; }
_record_build_stage() { :; }
_run_tenant_build() { :; }
tenant_repo() { printf '%s/ic\n' "$tenant_root"; }
tenant_lw_root() { printf '%s\n' "$tenant_root"; }
tenant_env_dir() { printf '%s/tenant-env\n' "$fixture_dir"; }
all_tenant_names() { printf 'fixture\n'; }
sudo() { [[ "${1:-}" == "-u" ]] || return 64; shift 2; "$@"; }
build_tenant fixture false true
[[ "$effective_revision" == "$base_head" ]] \
  || fail 'build-tenant rejected an older ancestor with a detached operator checkout'
# WI#970 (MR !2941 review ARZ-6): the real build_tenant records the bridge
# build identity. CI runs this harness as root, so the record must land in the
# fixture and never in production host state.
[[ -f "$fixture_dir/xmpp-bridge-builds/fixture-xmpp-bridge-build" ]] \
  || fail 'build-tenant did not record the bridge build identity inside the fixture'
build_all false true
[[ "$effective_revision" == "$base_head" ]] \
  || fail 'build-all rejected an older ancestor with a detached operator checkout'
git -C "$operator_root" checkout -q main

build_pebble_worker false false "$tenant_root"
[[ "$effective_revision" == "$base_head" ]] \
  || fail 'an ancestor on the operator release branch was not accepted'
assert_build_refusal older-selected-revision \
  'does not match selected operator revision' refs/heads/main "$tenant_head"

# WI#1346: run the actual operator probe against both Git revisions. The
# runtime substitutes only the task tools and preserves sh -c's arguments.
(
  unset LUNARWING_PEBBLE_TOOLCHAIN_SMOKE
  bin="$fixture_dir/bin"
  mkdir "$bin"
  export PATH="$bin:$PATH" STUB_TRACE="$smoke_trace"
  CONTAINER_RT="$bin/runtime"
  # shellcheck disable=SC2329 # Called by build_candidate_worker.
  tenant_candidate_lanes_file() { printf '%s/lanes\n' "$fixture_dir"; }
  cat >"$CONTAINER_RT" <<'EOF'
#!/bin/sh
set -eu
case "$1" in
  image) [ "$2" = inspect ]; echo true ;; # inherit toolchains from :latest
  tag|rmi) echo "$*" >>"$STUB_TRACE" ;;
  run)
    while [ "$1" != -lc ] && [ "$1" != -c ]; do shift; done
    shift
    exec /bin/sh -c "$@" ;;
  *) exit 1 ;;
esac
EOF
  for tool in ssh cargo rustc rustup; do ln -s /bin/true "$bin/$tool"; done
  printf '#!/bin/sh\necho amd64\n' >"$bin/dpkg"
  cat >"$bin/go" <<'EOF'
#!/bin/sh
set -eu
case "$1" in
  version) printf 'go version go%s\n' "$STUB_GO" ;;
  run)
    [ "$GOTOOLCHAIN:$GOPROXY" = local:off ] && [ -s "$2" ] || exit 1
    echo run >>"$STUB_TRACE" ;;
  *) exit 1 ;;
esac
EOF
  chmod +x "$bin"/{runtime,dpkg,go}
  check_go_probe() {  # <expected result> <compiler response> <build command>...
    local expected="$1" log="$fixture_dir/probe.log"
    export STUB_GO="$2"
    shift 2
    : >"$smoke_trace"
    if ( "$@" ) >"$log" 2>&1; then
      [[ "$expected" == pass && "$(<"$smoke_trace")" == $'run\nrun\ntag '* ]] \
        || fail "unexpected promotion for $STUB_GO: $(<"$smoke_trace")"
    elif [[ "$expected" != reject || -s "$smoke_trace" ]] \
        || ! grep -q 'task-shell toolchain smoke check failed' "$log"; then
      fail "unexpected failure for $STUB_GO: $(<"$log")"
    fi
  }
  check_go_probe pass '1.24.3 linux/amd64' build_pebble_worker false true "$tenant_root"
  candidate=(build_candidate_worker fixture pebble false refs/heads/main)
  check_go_probe pass '1.24.3 linux/amd64' "${candidate[@]}" "$base_head"
  check_go_probe reject '1.27.5 linux/amd64' "${candidate[@]}" "$base_head"
  git -C "$tenant_root" checkout -q --detach "$tenant_head"
  check_go_probe pass '1.27.5 linux/amd64' "${candidate[@]}" "$tenant_head"
  check_go_probe reject '1.24.3 linux/amd64' "${candidate[@]}" "$tenant_head"
  check_go_probe reject '1.27.5 linux/arm64' "${candidate[@]}" "$tenant_head"
)
git -C "$tenant_root" checkout -q --detach "$tenant_head"

expected_lane=kimicode4lunarwing
build_kimi_worker false false "" "$tenant_root"
expected_lane=pebble4lunarwing
expected_kimi_dockerfile="$(git -C "$tenant_root" show HEAD:kimicode4lunarwing/Dockerfile)"
[[ "$effective_revision" == "$tenant_head" && "$archived_dockerfile" == "$expected_kimi_dockerfile" ]] \
  || fail 'Kimi did not build from the validated operator archive'

build_pebble_worker false false "$tenant_root" origin/release
[[ "$effective_revision" == "$tenant_head" && "$archived_dockerfile" == "$expected_dockerfile" ]] \
  || fail 'upgrade-style origin/ref did not build the validated local release archive'
build_should_fail=true
if (build_pebble_worker false false "$tenant_root") >"$fixture_dir/build-failure.log" 2>&1; then
  fail 'forced container build failure was accepted'
fi
build_should_fail=false
failed_context="$(tail -n1 "$build_log")"
[[ "$failed_context" == "$archive_parent"/lw-worker-source.* && ! -e "$failed_context" ]] \
  || fail "failed build did not remove archived context: $failed_context"
grep -Fq 'pebble worker image build failed' "$fixture_dir/build-failure.log" \
  || fail 'forced build failure did not preserve the builder diagnostic'

printf 'dirty tenant edit\n' >>"$tenant_root/pebble4lunarwing/Dockerfile"
[[ "$archived_dockerfile" == "$expected_dockerfile" ]] \
  || fail 'a later working-tree edit changed the archived Dockerfile captured by the builder'
assert_build_refusal dirty-source 'dirty tenant checkout'
git_fixture "$tenant_root" checkout -q -- pebble4lunarwing/Dockerfile

# A conflicting pin is irrelevant to slim builds but must stop a toolchain
# build before invoking the runtime, even after the operator accepts the ref.
git -C "$tenant_root" show "$base_head:pebble4lunarwing/Dockerfile" >>"$tenant_root/pebble4lunarwing/Dockerfile"
git_fixture "$tenant_root" commit -qam unknown
unknown_head="$(git -C "$tenant_root" rev-parse HEAD)"
assert_build_refusal unknown-head "$unknown_head"
grep -Fq 'unknown to operator checkout' "$fixture_dir/unknown-head.log" \
  || fail 'unknown tenant HEAD refusal is not explicit'

# A tenant branch named for an operator remote branch or tag must not select it.
git -C "$operator_root" fetch -q "$tenant_root" HEAD:refs/remotes/origin/wip
git -C "$operator_root" tag old-release "$unknown_head"
git -C "$tenant_root" checkout -q -B wip
assert_build_refusal tenant-remote-ref 'not on operator release ref refs/heads/main'
git -C "$tenant_root" checkout -q -B old-release
assert_build_refusal tenant-tag-ref 'not on operator release ref refs/heads/main'
build_pebble_worker false false "$tenant_root" origin/wip
[[ "$effective_revision" == "$unknown_head" ]] \
  || fail 'an explicit operator remote ref was not honored'
assert_build_refusal ambiguous-go-pin 'expected exactly one reviewed Go archive pin' origin/wip "$unknown_head" true

# Committed links fail closed after provenance succeeds but before any build.
git -C "$tenant_root" checkout -q -B linked "$tenant_head"
ln -s Dockerfile "$tenant_root/pebble4lunarwing/archived-link"
git_fixture "$tenant_root" add -A
git_fixture "$tenant_root" commit -qm linked
git -C "$operator_root" fetch -q "$tenant_root" HEAD:refs/heads/link-check
assert_build_refusal linked-source 'contains a link or special file' refs/heads/link-check
[[ -z "$(find "$archive_parent" -mindepth 1 -maxdepth 1 -print -quit)" ]] \
  || fail 'link refusal left an archived context behind'

git_fixture "$operator_root" commit -qam main-only
off_ref_head="$(git -C "$operator_root" rev-parse HEAD)"
git -C "$tenant_root" fetch -q "$operator_root" main
git_fixture "$tenant_root" reset -q --hard "$off_ref_head"
assert_build_refusal off-release 'not on operator release ref refs/remotes/origin/release' origin/release

expected_archive=false
LUNARWING_ROOT="$reviewed_root"
unset LUNARWING_WORKER_BUILD_TMPDIR
BUILD_LIB="$(dirname "$MT_ADMIN")/mt-admin-lib/05-tenant-build.sh"
grep -Fq 'build_pebble_worker "false" "$with_toolchains" "$(tenant_lw_root "$name")"' "$BUILD_LIB" \
  || fail 'build-tenant does not pass the tenant revision source to the pebble builder'
grep -Fq 'build_pebble_worker "false" "$with_toolchains" "$worker_source_root"' "$BUILD_LIB" \
  || fail 'build-all does not pass the verified shared worker root to the pebble builder'
for lane in pebble4lunarwing opencode4lunarwing opencode2.4lunarwing kimicode4lunarwing; do
  grep -Fq "_prepare_worker_build_source \"\$source_root\" $lane" "$BUILD_LIB" \
    || fail "$lane does not use the shared operator-archive helper"
done
grep -Fq 'pebble)    LUNARWING_WORKER_IMAGE_TAG="$tag" build_pebble_worker "false" "$with_toolchains" "$lw_root" "$release_ref" "$selected_commit" || rc=$? ;;' "$BUILD_LIB" \
  || fail 'upgrade candidate builds do not forward the release ref, selected commit, and tenant source'
grep -Fq 'worker_paths+=(pebble4lunarwing)' "$BUILD_LIB" \
  || fail 'build-all dirty-source guard does not cover pebble4lunarwing'
grep -Fq 'git -C "$LUNARWING_ROOT" cat-file -e "${revision}^{commit}"' "$BUILD_LIB" \
  || fail 'tenant HEAD is not checked against operator objects'
grep -Fq 'git -C "$LUNARWING_ROOT" merge-base --is-ancestor "$revision" "$release_ref"' "$BUILD_LIB" \
  || fail 'tenant HEAD is not checked against the operator release ref'
grep -Fq 'git -C "$LUNARWING_ROOT" archive --format=tar --output="$archive"' "$BUILD_LIB" \
  || fail 'worker contexts are not archived from the operator checkout'
# WI#1089: the smoke helper is an operator-side tool, so it resolves from
# mt-admin's own location, not from LUNARWING_ROOT - which callers legitimately
# point at a tenant source root that carries no pebble4lunarwing/scripts. The
# LUNARWING_PEBBLE_TOOLCHAIN_SMOKE hook still wins.
grep -Fq 'smoke_lib_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"' "$BUILD_LIB" \
  || fail 'the smoke helper is not resolved from mt-admin itself'
grep -Fq 'local smoke_script="${LUNARWING_PEBBLE_TOOLCHAIN_SMOKE:-$smoke_lib_dir/../../../pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh}"' "$BUILD_LIB" \
  || fail 'the smoke helper default is not operator-side (BASH_SOURCE)'

tenant_head="$(git -C "$tenant_root" rev-parse HEAD)"

# WI#540: select the source owner before any git invocation. A permissive root
# safe.directory must never turn the revision probe into root execution of
# tenant repository configuration.
worker_source_git_def="$(awk '/^_worker_source_git\(\) \{/{f=1} f{print} f&&/^\}$/{exit}' "$BUILD_LIB")"
[[ "$worker_source_git_def" == *'owner="$(stat -c %U "$root" 2>/dev/null)" || return 1'* ]] \
  || fail 'worker source git does not resolve the source owner'
[[ "$worker_source_git_def" == *'caller="$(id -un)" || return 1'* ]] \
  || fail 'worker source git does not resolve the caller'
[[ "$worker_source_git_def" == *'if [[ "$owner" != "$caller" ]]; then'* ]] \
  || fail 'worker source git does not compare ownership'
[[ "$worker_source_git_def" == *'sudo -u "$owner" git -c safe.directory="$root" -C "$root" "$@"'* ]] \
  || fail 'worker source git owner path lacks its explicit safe.directory'
[[ "$worker_source_git_def" == *'git -c safe.directory= -C "$root" "$@"'* ]] \
  || fail 'worker source git caller path inherits safe.directory entries'
(
  caller_git_marker="$fixture_dir/caller-git-invoked"
  rm -f "$caller_git_marker"
  # Function mocks work on noexec temporary filesystems; mock exec as well so
  # the helper's production `exec sudo` shape reaches the sudo function.
  exec() { "$@"; }
  stat() { printf 'tenant\n'; }
  id() {
    [[ "${1:-}" == '-un' ]] || return 64
    printf 'root\n'
  }
  git() {
    : >"$caller_git_marker"
    return 64
  }
  sudo() {
    [[ "${1:-}" == '-u' && "${2:-}" == 'tenant' ]] || return 64
    shift 2
    [[ "${1:-}" == 'git' && "${2:-}" == '-c' && "${3:-}" == "safe.directory=$tenant_root" ]] \
      || return 64
    [[ "${4:-}" == '-C' && "${5:-}" == "$tenant_root" ]] || return 64
    [[ "${6:-}" == 'rev-parse' && "${7:-}" == '--verify' && "${8:-}" == 'HEAD' && $# -eq 8 ]] \
      || return 64
    command "$@"
  }
  foreign_head="$(_worker_source_git "$tenant_root" rev-parse --verify HEAD)" \
    || fail 'worker source git failed for a foreign-owned checkout'
  [[ ! -e "$caller_git_marker" ]] \
    || fail 'worker source git invoked git as the caller before checking ownership'
  [[ "$foreign_head" == "$tenant_head" ]] \
    || fail 'worker source git returned the wrong foreign-owned revision'
)
(
  caller_git_args="$fixture_dir/caller-git-args"
  rm -f "$caller_git_args"
  stat() { printf 'caller\n'; }
  id() {
    [[ "${1:-}" == '-un' ]] || return 64
    printf 'caller\n'
  }
  sudo() { return 64; }
  git() {
    printf '%s\n' "$@" >"$caller_git_args"
    command git "$@"
  }
  operator_head="$(command git -C "$operator_root" rev-parse --verify HEAD)"
  direct_head="$(_worker_source_git "$operator_root" rev-parse --verify HEAD)" \
    || fail 'worker source git failed for a caller-owned checkout'
  [[ "$direct_head" == "$operator_head" ]] \
    || fail 'worker source git changed the caller-owned revision result'
  mapfile -t direct_git_args <"$caller_git_args"
  [[ ${#direct_git_args[@]} -eq 7 ]] \
    || fail 'worker source git caller path passed unexpected git arguments'
  [[ "${direct_git_args[0]}" == '-c' && "${direct_git_args[1]}" == 'safe.directory=' ]] \
    || fail 'worker source git caller path did not reset safe.directory'
  [[ "${direct_git_args[2]}" == '-C' && "${direct_git_args[3]}" == "$operator_root" ]] \
    || fail 'worker source git caller path used the wrong checkout'
)

printf 'PASS: worker build provenance, archived contexts, owner-safe source git and target Go pins (WI#507/WI#539/WI#540/WI#1346)\n'
