#!/usr/bin/env bash
# shellcheck shell=bash
# shellcheck disable=SC2034  # state defaults here are consumed by sibling libraries/root
# shellcheck disable=SC2154  # constants and helpers are defined by the composition root
# shellcheck disable=SC2317  # functions here are only reached via the dispatcher in the composition root
#
# 05-tenant-build.sh — part of the lunarwing-mt-admin library.
#
# Tenant user/repo/checkout management, cgroup-bounded build runner,
# tenant/worker/DarkIRC builds, and WASM tool + channel installation.
#
# Sourced by ic/scripts/lunarwing-mt-admin.sh; do not execute directly. The
# composition root defines all constants and `set -euo pipefail` before any
# library is sourced.
#
# Extracted from the v2.0.8.0 monolith (goals item #9), keeping the library
# structure of ref2/sunburst/mtadmin-refactor-v2.0.6.0 per
# docs/proposals/MT-ADMIN-DECOMPOSITION.md. Pure line-range move: no function
# body was rewritten.


# ── User management ──────────────────────────────────────────────────────────

# Remove the tenant's rootless pause.pid when it is stale or foreign-owned:
# an empty/corrupt file, a dead pid, or a pid since REUSED by another user's
# process (host-ns /proc owner != tenant uid). A LIVE pause process owned by
# the tenant is kept (the "user already exists" resume path re-runs
# ensure_rootless_prereqs against a live tenant). Everything else is stale: a
# stale pause.pid makes EVERY podman call — including `podman system migrate`
# and the first pg container start — fail with "cannot re-exec process to
# join the existing user namespace" (the v1.1.4 O1 fault; see
# docs/bugs/history/OPENRC-MT-1.1.4-ISSUES.md and
# docs/bugs/BUG-workload-scope-podman-userns.md).
#
# The tenant's pause process (catatonit) runs as the tenant uid in the host
# ns, so /proc/<pid> ownership distinguishes it reliably. A bare `kill -0`
# (we run as root) would read a reused pid as "alive" and wrongly keep the
# stale file, leaving the fault unfixed.
#
# Shared by provisioning (ensure_rootless_prereqs) and the WI#142 runtime
# repair verb (`fix-podman-userns`).
#
# <runtime_dir> (optional) overrides the /run/user/<uid> root; tests use it to
# exercise the stale/foreign/keep branches against a fixture dir.
clean_stale_pause_pid() {
  local name="$1" uid="${2:-}" runtime_dir="${3:-}"
  if [[ -z "$uid" ]]; then
    uid="$(id -u "$name" 2>/dev/null)" || return 0
  fi
  if [[ -z "$runtime_dir" ]]; then
    runtime_dir="/run/user/$uid"
  fi
  local pause_pid pause_owner
  pause_pid="$runtime_dir/libpod/tmp/pause.pid"
  if [[ -f "$pause_pid" ]]; then
    pause_owner="$(cat "$pause_pid" 2>/dev/null || true)"
    if [[ -z "$pause_owner" ]] \
       || ! kill -0 "$pause_owner" 2>/dev/null \
       || [[ "$(stat -c %u "/proc/$pause_owner" 2>/dev/null || echo -1)" != "$uid" ]]; then
      rm -f "$pause_pid" 2>/dev/null || true
      say "removed stale or foreign-owned pause.pid for $name (uid $uid)"
    fi
  fi
}

# Provision rootless-podman prerequisites for a tenant user. Idempotent: skips
# anything already present, never overlaps existing subordinate-id ranges.
ensure_rootless_prereqs() {
  local name="$1" uid home start
  ensure_container_runtime
  uid="$(id -u "$name")" || die "cannot resolve uid for tenant '$name'"
  home="$(getent passwd "$name" | cut -d: -f6)"

  # Subordinate uid/gid ranges for the user namespace. useradd may pre-allocate
  # these (via /etc/login.defs); only add when absent, and append AFTER the
  # current max so a new tenant never overlaps an existing range (or eris).
  if ! grep -q "^${name}:" /etc/subuid 2>/dev/null; then
    start="$(awk -F: 'BEGIN{m=100000}{e=$2+$3; if(e>m)m=e}END{print m}' /etc/subuid 2>/dev/null)"
    usermod --add-subuids "${start}-$((start + 65535))" "$name" \
      || die "failed to allocate subuid range for $name (shadow with subid support required)"
    say "allocated subuid range ${start}-$((start + 65535)) for $name"
  fi
  if ! grep -q "^${name}:" /etc/subgid 2>/dev/null; then
    start="$(awk -F: 'BEGIN{m=100000}{e=$2+$3; if(e>m)m=e}END{print m}' /etc/subgid 2>/dev/null)"
    usermod --add-subgids "${start}-$((start + 65535))" "$name" \
      || die "failed to allocate subgid range for $name"
    say "allocated subgid range ${start}-$((start + 65535)) for $name"
  fi

  # Runtime dir (XDG_RUNTIME_DIR). linger (enabled in create_tenant_user)
  # recreates it at boot; create it now for immediate use. tmpfs, 0700, owned.
  install -d -m 0700 -o "$name" -g "$name" "/run/user/$uid"

  # A freshly (re)created tenant may REUSE a uid whose previous holder left
  # rootless-podman runtime state behind in /run/user/$uid: that dir is created by
  # `install -d` above (not by a login session), so logind/elogind never reaps it
  # when the prior tenant is removed (see remove_tenant_user). Clear stale state
  # so podman spawns a fresh pause process instead of failing on every call.
  clean_stale_pause_pid "$name" "$uid"

  # One-time rootless storage init (safe to re-run after subid changes).
  sudo -u "$name" env HOME="$home" XDG_RUNTIME_DIR="/run/user/$uid" \
    "$CONTAINER_RT" system migrate >/dev/null 2>&1 || true
  # Pre-warm the rootless userns pairing from the operator context (WI#142).
  # `system migrate` leaves NO pause process, so the tenant's user namespace
  # would otherwise be born by whichever podman invocation runs first — on
  # agent-driven tenants that is a tool shell inside a daemon-forked workload
  # scope, whose mount-namespace context later podman invocations (login
  # shells, mt-admin, other scopes) can fail to rejoin. Creating the pause
  # process here, from a plain host context, gives every later invocation —
  # in any context — a joinable, tenant-owned pairing from the start.
  # Best-effort: a failure here warns and the tenant still provisions.
  if ! sudo -u "$name" env HOME="$home" XDG_RUNTIME_DIR="/run/user/$uid" \
        "$CONTAINER_RT" ps >/dev/null 2>&1; then
    say "WARNING: could not pre-warm the rootless podman userns for $name; the first podman call will create it in its own context (see docs/bugs/BUG-workload-scope-podman-userns.md)" >&2
  fi
  say "rootless prerequisites ready for $name (subuid/subgid, /run/user/$uid, storage)"
}

# Idempotent: install/verify the tenant user's WASM build toolchain (rustup,
# stable default, and the wasm32-wasip2 target).
# Called from create_tenant_user (add-tenant) and as a build-tenant --with-wasm
# preflight, so a partial install (network hiccup, killed add-tenant) is
# repaired instead of silently disabling WASM builds forever.
# Returns 0 when the toolchain is usable, 1 (after a loud warning) when not.
ensure_tenant_wasm_toolchain() {
  local name="$1"
  local cargo_src='if [ -f "$HOME/.cargo/env" ]; then . "$HOME/.cargo/env"; else export PATH="$HOME/.cargo/bin:$PATH"; fi;'

  # Run rustup inside the tenant repo when it exists so rust-toolchain.toml
  # selects the pinned build toolchain: the wasm target must be added to (and
  # verified on) THAT toolchain, not the tenant's default, or the pinned build in
  # build-wasm-extensions.sh still can't find it.
  local repo repo_cd=""
  repo="$(tenant_repo "$name" 2>/dev/null || true)"
  [[ -n "$repo" && -d "$repo" ]] && repo_cd="cd '$repo' && "

  # Install rustup for tenant user if not already present. rustup-init is
  # staged under TMPDIR; on hosts mounting /tmp noexec it dies with "Cannot
  # execute ... rustup-init", so stage it in an exec-guaranteed dir under the
  # tenant home instead.
  if ! sudo -u "$name" bash -c "${cargo_src} command -v rustup" &>/dev/null; then
    say "installing rustup for $name ..."
    sudo -u "$name" bash -c 'mkdir -p "$HOME/tmp" && curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | TMPDIR="$HOME/tmp" sh -s -- -y' \
      || { say "WARNING: rustup installation failed for $name" >&2; }
  fi

  # Ensure a default toolchain is set (rustup install may leave none configured)
  if ! sudo -u "$name" bash -c "${cargo_src} rustup show active-toolchain" &>/dev/null; then
    say "setting default toolchain to stable for $name ..."
    sudo -u "$name" bash -c "${cargo_src} rustup default stable" \
      || say "WARNING: failed to set default toolchain for $name" >&2
  fi

  # First-party extensions use wit-bindgen and compile directly to Preview 2.
  say "ensuring WASM toolchain for $name ..."
  sudo -u "$name" bash -c "${cargo_src} ${repo_cd}rustup target add wasm32-wasip2 2>&1" || true

  # Final verification — loud, actionable, never fatal.
  local missing=()
  sudo -u "$name" bash -c "${cargo_src} ${repo_cd}rustup target list --installed 2>/dev/null | grep -q wasm32-wasip2" \
    || missing+=("wasm32-wasip2 target")
  if ((${#missing[@]} > 0)); then
    say "" >&2
    say "WARNING: WASM toolchain incomplete for $name — missing: ${missing[*]}" >&2
    say "         WASM extensions will NOT build. To fix, run:" >&2
    say "           sudo -u $name bash -lc 'rustup target add wasm32-wasip2'" >&2
    say "         then re-run: $0 build-tenant $name --with-wasm" >&2
    say "" >&2
    return 1
  fi
  return 0
}

# WI#707: `useradd --create-home` is a no-op when the home already exists, so a
# tenant that reuses the orphaned uid of a removed tenant inherits whatever the
# previous one left there: its rootless store, .env and workspace. Say whose
# tree it is before the new account gets it; the operator decides whether to
# remove it. A home owned by the account itself is the ordinary re-add case and
# stays silent.
_warn_foreign_tenant_home() {
  local name="$1" home owner_uid owner_name owner
  home="$(tenant_home "$name")"
  [[ -d "$home" ]] || return 0
  owner_uid="$(stat -c %u -- "$home" 2>/dev/null)" || return 0
  [[ "$owner_uid" =~ ^[0-9]+$ ]] || return 0
  owner_name="$(getent passwd "$owner_uid" 2>/dev/null | cut -d: -f1)" || owner_name=""
  [[ "$owner_name" != "$name" ]] || return 0
  if [[ -n "$owner_name" ]]; then
    owner="account '$owner_name' (uid $owner_uid)"
  else
    owner="the orphaned uid $owner_uid"
  fi
  say "" >&2
  say "WARNING: the home $home of tenant '$name' already exists and belongs to $owner, not to '$name'." >&2
  say "         useradd --create-home leaves an existing home in place, so this tenant would inherit whatever is in it (a previous tenant's rootless store, .env and workspace)." >&2
  say "         Inspect it and remove it before adding the tenant: rm -rf -- $home" >&2
  say "" >&2
}

create_tenant_user() {
  local name="$1"
  local add_docker_group="${2:-false}"

  _warn_foreign_tenant_home "$name"

  if id "$name" &>/dev/null; then
    say "user '$name' already exists"
  else
    useradd --create-home --shell /bin/bash --comment "LunarWing tenant $name" "$name"
    say "created user: $name"
  fi

  ensure_init_system

  # Rootless-podman prerequisites for the tenant (subuid/subgid, runtime dir,
  # storage). No-op when rootful (docker).
  ensure_container_runtime
  if [[ "$MT_ROOTLESS" == "true" ]]; then
    ensure_rootless_prereqs "$name"
  fi
  tenant_identity_record "$name" \
    || die "cannot record the uid of tenant '$name' in $TENANT_IDENTITY_DIR"

  # Persist a per-user runtime manager so /run/user/<uid> survives reboot. Works
  # on both systemd-logind and elogind (OpenRC) — capability-gated, not
  # systemd-only, so rootless podman keeps a runtime dir across reboots.
  if command -v loginctl >/dev/null 2>&1; then
    if loginctl enable-linger "$name" 2>/dev/null; then
      say "enabled linger for $name"
    fi
  fi

  if [[ "$add_docker_group" == "true" ]]; then
    ensure_container_runtime
    local group_name="$CONTAINER_RT"
    if getent group "$group_name" >/dev/null 2>&1; then
      usermod -aG "$group_name" "$name"
      # WI#389: rootless podman needs no group membership — this opt-in only
      # matters when the tenant must reach a shared rootful daemon socket
      # (access to an unrestricted root-run daemon is host-equivalent).
      say "added $name to $group_name group (not needed for rootless podman; only for shared rootful daemon access)"
    else
      say "WARNING: group '$group_name' does not exist; skipping"
    fi
  fi

  local lw_root
  lw_root="$(tenant_lw_root "$name")"
  sudo -u "$name" mkdir -p \
    "$lw_root/env" \
    "$lw_root/state/channels" \
    "$lw_root/state/tools" \
    "$lw_root/state/xmpp" \
    "$lw_root/logs" \
    "$lw_root/run"
  # WI#446 (run-166 LF-8): root's chmod followed a tenant-planted symlink at
  # the env dir name — run it as the tenant, the directory's owner.
  sudo -u "$name" chmod 0700 -- "$lw_root/env"
  # WI#1113: the tenant-side mkdir above took the tenant account's umask, so
  # on a umask-002 host the artifact directories land 0775 and the
  # owned-parent writers refuse every publish into them. Normalize them here,
  # at creation, so the first install cannot degrade to no provenance.
  tenant_dir_owned_parent_ok "$name" "$lw_root/state/channels" \
    && tenant_dir_owned_parent_ok "$name" "$lw_root/state/tools" \
    || die "could not normalize the artifact directory mode for tenant '$name' under $lw_root/state"
  say "created directories under $lw_root"

  ensure_tenant_wasm_toolchain "$name" || true
}

# ── Former tenant accounts (WI#688) ──────────────────────────────────────────
#
# A rootless tenant's containers, egress network and namespace keeper live in
# its own store and run as its uid or its subordinate uids. Once the account
# is gone mt-admin cannot ask that store anything, and flushing the tenant's
# egress allowlist is safe only when nothing of the old identity still runs
# (WI#357, WI#638): `userdel -f`, or an account deleted under running
# containers, can leave workers attached to the per-tenant network. The uid
# and subordinate ranges are recorded while the account exists, so a removal
# without the account can prove from the process table that none is left.

tenant_identity_path() { printf '%s/%s\n' "$TENANT_IDENTITY_DIR" "$1"; }

# Record (or refresh) the tenant's uid and subordinate uid ranges in a
# root-owned 0644 file. Needs the account.
tenant_identity_record() {
  local name="$1" uid owner start count ranges="" path tmp
  uid="$(id -u "$name" 2>/dev/null)" || return 1
  [[ "$uid" =~ ^[0-9]+$ ]] || return 1
  if [[ -f "$TENANT_SUBUID_FILE" ]]; then
    while IFS=: read -r owner start count || [[ -n "$owner" ]]; do
      [[ "$owner" == "$name" || "$owner" == "$uid" ]] || continue
      [[ "$start" =~ ^[0-9]+$ && "$count" =~ ^[1-9][0-9]*$ ]] || continue
      ranges+="SUBUID=${start}:${count}"$'\n'
    done <"$TENANT_SUBUID_FILE"
  fi
  [[ ! -L "$TENANT_IDENTITY_DIR" ]] || return 1
  if [[ "$(command id -u)" == 0 ]]; then
    install -d -o root -g root -m 0755 "$TENANT_IDENTITY_DIR" || return 1
  else
    install -d -m 0755 "$TENANT_IDENTITY_DIR" || return 1
  fi
  path="$(tenant_identity_path "$name")"
  tmp="$(mktemp "$path.tmp.XXXXXX")" || return 1
  if ! printf 'UID=%s\n%s' "$uid" "$ranges" >"$tmp" || ! chmod 0644 "$tmp" \
      || ! mv -f -- "$tmp" "$path"; then
    rm -f -- "$tmp"
    return 1
  fi
}

# Whether the local files database names the account: 0 when it does, 1 when
# it does not, 2 when that cannot be told (unreadable file, or a NIS-compat
# `+`/`-` entry that hands lookups to another source).
_tenant_in_passwd_file() {
  local user rest
  [[ -f "$TENANT_PASSWD_FILE" && -r "$TENANT_PASSWD_FILE" ]] || return 2
  while IFS=: read -r user rest || [[ -n "$user" ]]; do
    [[ "$user" != [+-]* ]] || return 2
    [[ "$user" != "$1" ]] || return 0
  done <"$TENANT_PASSWD_FILE"
  return 1
}

# The tenant account's state: 0 when it exists, 2 when it is gone, 1 when that
# cannot be told. glibc's getent exits 2 whenever getpwnam finds nothing, also
# when an NSS backend (sssd, LDAP) is down, so "not found" alone cannot mean
# gone. mt-admin creates tenants with useradd, so the local files database is
# authoritative: gone means absent from it AND not found by the full lookup.
# A failed lookup must never count as gone, or the store checks are skipped.
tenant_account_state() {
  local rc=0
  id -u "$1" >/dev/null 2>&1 && return 0
  _tenant_in_passwd_file "$1" || rc=$?
  ((rc == 1)) || return 1
  rc=0
  getent passwd "$1" >/dev/null 2>&1 || rc=$?
  ((rc == 2)) && return 2
  return 1
}

# True when the tenant's containers live in its own rootless store and the
# account that owns that store is gone. Rootful runtimes need no account.
tenant_rootless_account_gone() {
  local rc=0
  ensure_container_runtime
  [[ "$MT_ROOTLESS" == true ]] || return 1
  tenant_account_state "$1" || rc=$?
  ((rc == 2))
}

# The uid recorded for a tenant, or nothing.
tenant_identity_uid() {
  local path line
  path="$(tenant_identity_path "$1")"
  [[ -f "$path" && ! -L "$path" ]] || return 0
  while IFS= read -r line || [[ -n "$line" ]]; do
    [[ "$line" == UID=* ]] && printf '%s\n' "${line#UID=}" && return 0
  done <"$path"
  return 0
}

# Read one /proc status file's Uid: line into the caller's `ids` array.
# Returns 1 when the file cannot be read or has no well-formed Uid: line.
_tenant_status_uids() {
  local content line
  # Read the file whole: procfs regenerates a status file on every seek, and
  # line-by-line reads (which seek back after each line) can misalign and lose
  # the Uid: line when the task changes state in between.
  # cat, not $(<file): under `set -e` bash 5.2 ends the shell when the
  # redirection of $(<file) fails, before a `||` branch can say why. A failed
  # cat is an ordinary command failure the caller can handle.
  content="$(cat -- "$1" 2>/dev/null)" || return 1
  content=$'\n'"$content"
  [[ "$content" == *$'\n'Uid:* ]] || return 1
  line="${content#*$'\n'Uid:}"
  line="${line%%$'\n'*}"
  [[ "$line" =~ ^[[:space:]]*([0-9]+)[[:space:]]+([0-9]+)[[:space:]]+([0-9]+)[[:space:]]+([0-9]+) ]] \
    || return 1
  ids=("${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}" "${BASH_REMATCH[4]}")
}

# Compare the recorded subordinate ranges with the current file. A deleted
# account normally has no entry of its own; stale entries for its name/uid must
# match the record, and no other account may now own any part of those ranges.
# Uses the caller's starts and counts arrays.
_tenant_subuid_record_current() {
  local name="$1" uid="$2" owner start count range i
  local current_owned=false
  local -A current_ranges=()
  [[ -f "$TENANT_SUBUID_FILE" && -r "$TENANT_SUBUID_FILE" ]] || {
    say "ERROR: cannot read current subordinate uid ranges from $TENANT_SUBUID_FILE" >&2
    return 1
  }
  while IFS=: read -r owner start count || [[ -n "$owner" ]]; do
    [[ -n "$owner" && "$owner" != \#* ]] || continue
    if [[ ! "$start" =~ ^[0-9]+$ || ! "$count" =~ ^[1-9][0-9]*$ ]]; then
      say "ERROR: invalid entry '$owner:$start:$count' in current $TENANT_SUBUID_FILE" >&2
      return 1
    fi
    range="$start:$count"
    if [[ "$owner" == "$name" || "$owner" == "$uid" ]]; then
      current_owned=true
      current_ranges["$range"]=1
      for i in "${!starts[@]}"; do
        [[ "${starts[i]}:${counts[i]}" != "$range" ]] || continue 2
      done
      say "ERROR: current $TENANT_SUBUID_FILE range '$range' for '$owner' is absent from the identity record of '$name'; the current-side range differs" >&2
      return 1
    fi
    for i in "${!starts[@]}"; do
      if ((start < starts[i] + counts[i] && starts[i] < start + count)); then
        say "ERROR: current $TENANT_SUBUID_FILE entry '$owner:$range' overlaps recorded range '${starts[i]}:${counts[i]}' for '$name'; the current file and identity record differ. Stop and remove '$owner' and its workloads (for a LunarWing tenant, save any data you need from '$owner' first, then run 'remove-tenant $owner --purge'), then rerun; the former range cannot be released while reused" >&2
        return 1
      fi
    done
  done <"$TENANT_SUBUID_FILE"
  [[ "$current_owned" == true ]] || return 0
  for i in "${!starts[@]}"; do
    range="${starts[i]}:${counts[i]}"
    [[ -n "${current_ranges[$range]+present}" ]] && continue
    say "ERROR: recorded range '$range' is absent from the current $TENANT_SUBUID_FILE entries for '$name'; the record-side range differs" >&2
    return 1
  done
}

# A readable mt-admin status file is not proof of a complete /proc: a PID
# namespace or LSM can hide every other task. PID 1 must be visible, be a
# supported host init, and have the same root directory as this mt-admin.
_tenant_proc_host_visible() {
  local root="$TENANT_PROC_ROOT" comm
  if [[ ! -r "$root/1/status" || ! -r "$root/1/comm" ]]; then
    say "ERROR: cannot verify that $root/1 is the host init; the process table may be namespace- or LSM-filtered" >&2
    return 1
  fi
  # cat, not $(<file), for the same bash 5.2 reason as _tenant_status_uids.
  comm="$(cat -- "$root/1/comm" 2>/dev/null)" || comm=""
  case "$comm" in
    systemd|init|sysvinit|openrc-init) ;;
    *)
      say "ERROR: $root/1 is not a supported host init (comm: ${comm:-unreadable}); refusing to trust a partial process table" >&2
      return 1 ;;
  esac
  if [[ ! "$root/1/root" -ef / ]]; then
    say "ERROR: $root/1 has a different root directory; refusing to trust a non-host process table" >&2
    return 1
  fi
}

# cgroup membership cannot be escaped by forking. The kernel's populated bit
# covers the whole subtree in one read, so a process moving between children
# cannot hide between separate cgroup.procs reads.
_tenant_cgroup_tree_empty() {
  local label="$1" root="$2" events key value rest populated=""
  [[ -e "$root" ]] || return 0
  [[ -d "$root" && -r "$root" ]] || {
    say "ERROR: cannot inspect $label cgroup $root" >&2
    return 1
  }
  # cat, not $(<file): see _tenant_status_uids. Under bash 5.2 the failed
  # redirection would end mt-admin before this refusal could be printed.
  events="$(cat -- "$root/cgroup.events" 2>/dev/null)" || {
    say "ERROR: cannot read $root/cgroup.events; cannot prove the $label cgroup empty" >&2
    return 1
  }
  while read -r key value rest; do
    [[ "$key" == populated ]] || continue
    if [[ -n "$rest" || -n "$populated" || ! "$value" =~ ^[01]$ ]]; then
      populated=invalid
      break
    fi
    populated="$value"
  done <<<"$events"
  case "$populated" in
    0) return 0 ;;
    1)
      say "ERROR: $label cgroup $root is not empty (cgroup.events populated=1); stop $label before removal" >&2
      return 1
      ;;
    *)
      say "ERROR: $root/cgroup.events has no single valid populated value; cannot prove the $label cgroup empty" >&2
      return 1
      ;;
  esac
}

_tenant_former_cgroups_idle() {
  local name="$1" uid="$2" root="$TENANT_CGROUP_ROOT" svc worker
  [[ -r "$root/cgroup.controllers" ]] || {
    say "ERROR: cgroup v2 is not readable at $root; cannot close the fork/exit race in the process-table proof" >&2
    return 1
  }
  if ! ensure_init_system || [[ -z "$INIT_SYSTEM" ]]; then
    say "ERROR: cannot detect the init system; cannot prove the cgroup tree of '$name' empty" >&2
    return 1
  fi
  if [[ "$INIT_SYSTEM" == systemd ]]; then
    _tenant_cgroup_tree_empty "systemd user-${uid}.slice" "$root/user.slice/user-${uid}.slice" || return 1
    _tenant_cgroup_tree_empty "systemd user-${uid}.slice" "$root/user-${uid}.slice" || return 1
    return 0
  fi
  _tenant_cgroup_tree_empty "tenant $name" "$root/lunarwing-${name}" || return 1
  local -a services=(
    "lunarwing-${name}" "xmpp-bridge-${name}" "lunarwing-proxy-${name}"
    "lunarwing-weechat-adapter-${name}" "lunarwing-weechat-${name}"
    "lunarwing-darkirc-adapter-${name}" "lunarwing-darkirc-${name}" "weechat-${name}"
  )
  for worker in nanocode pebble opencode opencode2 lunardepth kimi vision voice pg; do
    services+=(
      "lunarwing-${worker}-${name}" "lunarwing-${worker}-${name}-sup"
      "lunarwing-${worker}-task-${name}" "lunarwing-${worker}-task-${name}-sup"
    )
  done
  for svc in "${services[@]}"; do
    _tenant_cgroup_tree_empty "OpenRC service $svc" "$root/openrc.$svc" || return 1
  done
}

# Prove that no process or thread of the removed tenant's recorded uid or
# subordinate uid ranges exists (real, effective, saved or filesystem uid;
# threads can carry credentials of their own). Prints the reason and returns 1
# when that cannot be shown: no record, a malformed or stale record, a partial
# process table, a non-empty tenant cgroup, or a matching live task.
tenant_former_identity_idle() {
  local name="$1" path line value uid="" uids=0 start count matches="" nmatch=0
  local seen=0 holder
  local -a starts=() counts=()
  path="$(tenant_identity_path "$name")"
  if [[ -L "$path" ]]; then
    say "ERROR: the identity record $path is a symbolic link; refusing to trust it" >&2
    return 1
  fi
  if [[ ! -f "$path" ]]; then
    say "ERROR: tenant account '$name' is gone and no uid was recorded for it in $path. Either the tenant was already removed (a finished removal deletes the record), or it was added before WI#688. For the second case see \"Removal after the tenant account is gone\" in docs/ops/WORKER-CONTAINERS.md: prove that no process or thread of its former uid or subordinate uid range remains (ps -eLo ruid,euid,suid,fsuid,pid,args), then record them as 'UID=<uid>' and 'SUBUID=<start>:<count>' lines in that file and rerun." >&2
    return 1
  fi
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ "$line" == *$'\r'* ]]; then
      say "ERROR: carriage return in $path; the record must use plain newlines" >&2
      return 1
    fi
    case "$line" in
      UID=*)
        uid="${line#UID=}"
        uids=$((uids + 1))
        ;;
      SUBUID=*)
        value="${line#SUBUID=}"
        start="${value%%:*}"
        count="${value#*:}"
        if [[ ! "$start" =~ ^[0-9]+$ || ! "$count" =~ ^[1-9][0-9]*$ ]]; then
          say "ERROR: invalid subordinate uid range '$value' in $path" >&2
          return 1
        fi
        starts+=("$start")
        counts+=("$count")
        ;;
      '') ;;
      *) say "ERROR: unexpected line in $path" >&2; return 1 ;;
    esac
  done <"$path"
  if ((uids != 1)); then
    say "ERROR: $path must hold exactly one UID= line, it holds $uids" >&2
    return 1
  fi
  if [[ ! "$uid" =~ ^[0-9]+$ ]] || ((uid < 1000)); then
    say "ERROR: no valid tenant uid recorded in $path" >&2
    return 1
  fi
  if ((${#starts[@]} == 0)); then
    say "ERROR: no subordinate uid range recorded in $path; the rootless containers of '$name' cannot be ruled out" >&2
    return 1
  fi
  _tenant_subuid_record_current "$name" "$uid" || return 1
  holder="$(getent passwd "$uid" 2>/dev/null | cut -d: -f1)" || holder=""
  if [[ -n "$holder" ]]; then
    say "ERROR: the former uid $uid of '$name' now belongs to account '$holder'; its processes cannot be told apart. Stop and remove '$holder' and its workloads (for a LunarWing tenant, save any data you need from '$holder' first, then run 'remove-tenant $holder --purge'), then rerun; the former identity cannot be released while reused" >&2
    return 1
  fi
  _tenant_proc_host_visible || return 1
  _tenant_former_cgroups_idle "$name" "$uid" || return 1
  # Empty cgroup trees close the fork/exit race: a child inherits its parent's
  # cgroup. Two fresh process-table passes additionally check per-thread
  # credentials and any relevant process outside the known service trees.
  local pass
  for pass in 1 2; do
    seen=0
    nmatch=0
    matches=""
    _tenant_scan_former_uids "$name" || return 1
    if ((seen == 0)); then
      say "ERROR: cannot read the process table under $TENANT_PROC_ROOT; cannot prove that no process of '$name' remains" >&2
      return 1
    fi
    if ((nmatch > 0)); then
      say "ERROR: $nmatch process or thread entries of the former uid $uid of '$name' or its subordinate uids still run (${matches}); stop them before removal" >&2
      return 1
    fi
  done
}

# One pass over the process and thread table, with fresh listings. Uses the
# caller's uid, starts and counts; adds to its seen, nmatch and matches.
# Returns 1 when the status of a live task cannot be read.
_tenant_scan_former_uids() {
  local name="$1" status task leader ent i hit
  local -a ids=()
  for status in "$TENANT_PROC_ROOT"/[0-9]*/status "$TENANT_PROC_ROOT"/[0-9]*/task/[0-9]*/status; do
    task="${status%/status}"
    # The thread-group leader's own task entry repeats its status file.
    if [[ "$task" == */task/* ]]; then
      leader="${task%/task/*}"
      [[ "${task##*/}" != "${leader##*/}" ]] || continue
    fi
    if ! _tenant_status_uids "$status"; then
      # A task that exited between the listing and the read is gone; one that
      # still exists and cannot be read cannot be ruled out.
      [[ -e "$task" ]] || continue
      say "ERROR: cannot read $status of a live task; cannot prove that no process of '$name' remains" >&2
      return 1
    fi
    seen=$((seen + 1))
    hit=false
    for ent in "${ids[@]}"; do
      [[ "$ent" =~ ^[0-9]+$ ]] || continue
      if ((ent == uid)); then
        hit=true
        break
      fi
      for i in "${!starts[@]}"; do
        if ((ent >= starts[i] && ent < starts[i] + counts[i])); then
          hit=true
          break 2
        fi
      done
    done
    [[ "$hit" == true ]] || continue
    if ((nmatch < 5)); then
      matches+="${matches:+, }${task#"$TENANT_PROC_ROOT"/}"
    fi
    nmatch=$((nmatch + 1))
  done
}

# WI#707: an account that is already gone leaves nothing for userdel, so the
# former home, with the rootless store inside it, is owned by the orphaned uid
# and only this path can remove it. --purge means "delete the user and the
# home", so it removes the tree; a removal without purge keeps it and warns,
# because a later re-add may want the data. The removal itself succeeds either
# way when it cannot take the tree: it reports what it could not do instead of
# overclaiming. Purging also reaps /run/user/<uid>; the account is gone, so the
# uid comes from the identity record, with the same uid>=1000 and no-holder
# guards the account-present purge path uses.
_remove_gone_tenant_user_home() {
  local name="$1" purge="$2"
  local home former_uid
  if [[ -z "$name" ]]; then
    say "ERROR: empty tenant name; refusing to touch a home directory" >&2
    return 1
  fi
  home="$(tenant_home "$name")"
  former_uid="$(tenant_identity_uid "$name")"
  if [[ -d "$home" ]]; then
    if [[ "$purge" != "true" ]]; then
      say "WARNING: tenant account '$name' was already gone; its former home $home stays, owned by the orphaned uid ${former_uid:-(unrecorded)}. The next useradd may reuse that uid: remove the home before the next add-tenant." >&2
      return 0
    fi
    if rm -rf -- "$home" && [[ ! -d "$home" ]]; then
      say "removed the former home $home of the gone tenant account '$name'"
    else
      say "WARNING: could not remove the former home $home of the gone tenant account '$name' (busy mounts?); remove it manually: rm -rf -- $home" >&2
    fi
  else
    say "tenant account '$name' and its former home were already gone"
  fi
  [[ "$purge" == "true" ]] || return 0
  if [[ "$former_uid" =~ ^[0-9]+$ ]] && ((former_uid >= 1000)) \
     && ! getent passwd "$former_uid" >/dev/null 2>&1 \
     && [[ -d "/run/user/$former_uid" ]]; then
    rm -rf "/run/user/$former_uid" 2>/dev/null || true
    if [[ -d "/run/user/$former_uid" ]]; then
      say "WARNING: could not fully remove rootless runtime dir /run/user/$former_uid (busy mounts?); remove manually once released" >&2
    else
      say "reaped stale rootless runtime dir /run/user/$former_uid"
    fi
  fi
}

remove_tenant_user() {
  local name="$1"
  local purge="${2:-false}"

  # WI#688: an account that is already gone leaves nothing for userdel. Its
  # former home, with the rootless store inside it, stays owned by the orphaned
  # uid, which the next useradd may hand to a new account.
  local state=0
  if [[ -z "$name" ]]; then
    say "ERROR: empty tenant name; refusing user removal" >&2
    return 1
  fi
  tenant_account_state "$name" || state=$?
  if ((state == 2)); then
    _remove_gone_tenant_user_home "$name" "$purge" || return 1
    return 0
  elif ((state != 0)); then
    say "ERROR: cannot look up the account of tenant '$name'; not removing it" >&2
    return 1
  fi

  ensure_init_system

  # Capture the uid BEFORE userdel removes the passwd entry — needed below to
  # reap the rootless runtime dir (/run/user/<uid>) once the account is gone.
  local _uid; _uid="$(id -u "$name" 2>/dev/null || true)"

  # Stop the per-user runtime manager so it doesn't keep/recreate /run/user/<uid>.
  # loginctl is provided by systemd-logind AND elogind (OpenRC), so gate on the
  # binary, not the init system — otherwise linger is never disabled on OpenRC.
  if command -v loginctl >/dev/null 2>&1; then
    loginctl disable-linger "$name" 2>/dev/null || true
  fi

  if [[ "$purge" == "true" ]]; then
    # Tear the user session down BEFORE userdel. Running userdel immediately after
    # disable-linger races the still-stopping user@<uid>.service and fails with
    # "user busy" (exit 8); previously that error was swallowed (2>/dev/null||true)
    # and "removed user" printed anyway, leaving orphaned accounts/home dirs.
    if [[ "$INIT_SYSTEM" == "systemd" ]]; then
      loginctl terminate-user "$name" 2>/dev/null || true
      if [[ -n "$_uid" ]]; then
        local _w=0
        while [[ -d "/run/user/$_uid" ]] && (( _w < 20 )); do sleep 0.5; _w=$((_w + 1)); done
      fi
    fi
    pkill -KILL -u "$name" 2>/dev/null || true
    # `userdel -r` prints a benign "mail spool not found" warning but still exits 0;
    # a real failure (user busy) exits nonzero — surface it instead of hiding it.
    if userdel -r "$name" 2>/dev/null; then
      say "removed user and home directory: $name"
    elif ! getent passwd "$name" >/dev/null 2>&1; then
      # Account gone but userdel exited nonzero (e.g. exit 12: home removal failed
      # on a busy mount / immutable file). Don't overclaim the home dir was removed.
      say "user '$name' account removed (userdel -r exited nonzero — home dir may persist; verify $(tenant_home "$name"))"
    else
      say "WARNING: failed to remove user '$name' (still present); remove manually: userdel -r $name"
    fi

    # O1 teardown half: /run/user/<uid> is created by `install -d` in
    # ensure_rootless_prereqs (not by a login session), so logind/elogind never
    # reaps it on disable-linger/terminate-user. Left behind, its stale libpod
    # pause.pid breaks the NEXT tenant that REUSES this uid. Remove it explicitly
    # once the account is gone. Guard on a real tenant uid (>=1000) so we never
    # touch root's or a system user's runtime dir.
    if [[ -n "$_uid" ]] && (( _uid >= 1000 )) \
       && ! getent passwd "$name" >/dev/null 2>&1 \
       && ! getent passwd "$_uid" >/dev/null 2>&1 \
       && [[ -d "/run/user/$_uid" ]]; then
      rm -rf "/run/user/$_uid" 2>/dev/null || true
      if [[ -d "/run/user/$_uid" ]]; then
        say "WARNING: could not fully remove rootless runtime dir /run/user/$_uid (busy mounts?); remove manually once released" >&2
      else
        say "reaped stale rootless runtime dir /run/user/$_uid"
      fi
    fi
  else
    say "user $name preserved (use --purge to remove)"
  fi
}

# ── Repo cloning ─────────────────────────────────────────────────────────────

clone_tenant_repo() {
  local name="$1"
  local dest
  dest="$(tenant_lw_root "$name")"

  if [[ -d "$dest/.git" ]] && [[ -d "$dest/ic" ]]; then
    say "repo already cloned at $dest"
    return 0
  fi
  # Clean up incomplete clone (has .git but missing content)
  if [[ -d "$dest/.git" ]] && [[ ! -d "$dest/ic" ]]; then
    say "incomplete clone detected, removing .git and re-cloning ..."
    rm -rf "$dest/.git"
  fi

  say "cloning repo from $SOURCE_REPO to $dest ..."
  local -a safedir=(-c "safe.directory=$dest" -c "safe.directory=$SOURCE_REPO")
  # A shallow SOURCE_REPO (scratch/harness checkouts prepared with
  # `git fetch --depth`/`--shallow-since`) cannot serve plain fetches:
  # upload-pack aborts with "did not send all necessary objects", and the
  # checkout below then fails pathspec, leaving an unusable half-clone.
  # A depth-bounded fetch negotiates the source's shallow boundary instead.
  # Full-depth sources keep the historical full-clone behavior.
  local -a depth_args=()
  if [[ "$(git "${safedir[@]}" -C "$SOURCE_REPO" rev-parse --is-shallow-repository 2>/dev/null)" == "true" ]]; then
    say "source repo is shallow — tenant clone bounded with --depth=10000"
    depth_args=(--depth=10000)
  fi
  if [[ -d "$dest" ]] && [[ -n "$(ls -A "$dest")" ]]; then
    # Directory already has content (env/, state/, etc.) — init in place
    git "${safedir[@]}" init "$dest" >/dev/null
    git "${safedir[@]}" -C "$dest" remote add origin "$SOURCE_REPO"
    git "${safedir[@]}" -C "$dest" fetch "${depth_args[@]}" origin --quiet
    local branch
    branch="$(git "${safedir[@]}" -C "$SOURCE_REPO" symbolic-ref --short HEAD 2>/dev/null || echo staging)"
    git "${safedir[@]}" -C "$dest" checkout -b "$branch" "origin/$branch" 2>&1 | tail -1
  else
    git "${safedir[@]}" clone --single-branch "${depth_args[@]}" "$SOURCE_REPO" "$dest" 2>&1 | tail -1
  fi
  chown -R "$name:$name" "$dest"
  say "repo cloned for $name"
}

# Run one tenant build inside a temporary cgroup v2 directory with the BUILD_*
# memory ceilings — the OpenRC-portable equivalent of the systemd BUILD_SLICE
# scope (work item #54). When the pre-delegated tenant subtree exists
# (setup-cgroups; docs/ops/PREDELEGATED_SUBTREE_CGROUPS.md), the build cgroup is
# created inside it as lunarwing-<name>/build; otherwise a root-level
# lunarwing-build-<name> cgroup is used so builds stay bounded on hosts where
# the subtree has not been deployed yet. The setup-complete flag lets the
# caller distinguish setup failure from every possible build exit status.
_run_tenant_build_cgroup() {
  local name="$1" build_cmd="$2"
  local root cg uid gid home
  _OPENRC_BUILD_CGROUP_SETUP_COMPLETE=false
  root="$(_openrc_cgroup_root)"
  if [[ -d "$root/lunarwing-$name" ]]; then
    cg="$root/lunarwing-$name/build"
  else
    cg="$root/lunarwing-build-$name"
  fi
  uid="$(id -u "$name" 2>/dev/null)" || return 1
  gid="$(id -g "$name" 2>/dev/null)" || return 1
  home="$(_tenant_home_dir "$name")" || return 1
  if [[ -e "$cg" ]]; then
    # Stale cgroup from an interrupted run: reap it before reusing the name.
    _openrc_build_cgroup_cleanup "$cg" || return 1
  fi
  if ! _openrc_build_memory_controller_ready "$root"; then
    say "memory controller is unavailable for $name build cgroup" >&2
    return 1
  fi
  if [[ "$cg" == "$root/lunarwing-$name/build" ]] \
    && ! _openrc_build_memory_controller_ready "$root/lunarwing-$name"; then
    say "memory controller is unavailable in the $name cgroup subtree" >&2
    return 1
  fi
  mkdir "$cg" || return 1
  if ! _openrc_build_cgroup_set_memory_limits "$cg"; then
    _openrc_build_cgroup_cleanup "$cg" || true
    return 1
  fi
  local rc=0
  _run_tenant_build_cgroup_spawn "$name" "$uid" "$gid" "$home" "$cg" "$build_cmd" || rc=$?
  if ! _openrc_build_cgroup_cleanup "$cg"; then
    say "WARNING: could not clean up build cgroup $cg" >&2
    (( rc != 0 )) || rc=1
  fi
  return "$rc"
}

# Spawn the tenant build behind a rendezvous gate, migrate it into the build
# cgroup as root, then release it — Option A (root-side migrate + drop privs)
# from docs/ops/PREDELEGATED_SUBTREE_CGROUPS.md. Unlike the old tenant
# self-migration this needs no tenant write access on any cgroup.procs, no
# chown delegation, and no PAM hook, so bounding works on every OpenRC host;
# every child the build spawns inherits membership at fork.
#
# The gate is a "go" file the wrapper polls for: it cannot start the build
# before the migration write lands, and a failed migration kills the wrapper
# before the build ever runs (setup stays incomplete, so the caller falls
# back to the nice'd invocation). A poll loop is used instead of a FIFO/signal
# rendezvous because both of those have unfixable races here: FIFO open/read
# semantics deadlock once inherited writer fds enter the picture, and
# SIGCONT sent before a self-SIGSTOP is lost. The loop is bounded so an
# aborted mt-admin can never leave a wrapper parked forever.
_run_tenant_build_cgroup_spawn() {
  local name="$1" uid="$2" gid="$3" home="$4" cg="$5" build_cmd="$6"
  local sync_dir build_pid rc=0
  sync_dir="$(mktemp -d "${TMPDIR:-/tmp}/lunarwing-build-sync.XXXXXXXX")" || return 1
  # The tenant wrapper must be able to stat the go file inside.
  chmod 0755 "$sync_dir" || { rm -rf "$sync_dir"; return 1; }
  setpriv --reuid="$uid" --regid="$gid" --clear-groups \
    env HOME="$home" USER="$name" LOGNAME="$name" \
      PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/opt/bin" \
    bash -c 'for ((i=0; i<600; i++)); do
               [[ -e "$2" ]] && break
               sleep 0.05
             done
             [[ -e "$2" ]] || exit 125
             exec nice -n 10 bash -c "$1"' _ "$build_cmd" "$sync_dir/go" &
  build_pid=$!
  if { printf '%s' "$build_pid" >"$cg/cgroup.procs"; } 2>/dev/null; then
    _OPENRC_BUILD_CGROUP_SETUP_COMPLETE=true
    : >"$sync_dir/go"
    wait "$build_pid" || rc=$?
  else
    kill -KILL "$build_pid" 2>/dev/null || true
    wait "$build_pid" 2>/dev/null || true
    say "cgroup v2 root-side migration failed for $name build; bounding ineffective, falling back" >&2
    rc=1
  fi
  rm -rf "$sync_dir"
  return "$rc"
}

# Run one tenant build step with resource bounding (BUG-005). On systemd the
# step runs as a transient scope in BUILD_SLICE via the tenant's own user
# manager, so cargo/rustc memory is capped and accounted outside both the
# operator's session and the daemon service. On other init systems a
# temporary cgroup v2 directory provides the same ceilings (work item #54);
# the build is placed there by root-side migration, so no tenant-side cgroup
# write access is required. Falls back to a plain nice'd invocation only when
# neither mechanism can be set up, so a missing cgroup setup never breaks the
# build.
_run_tenant_build() {
  local name="$1" build_cmd="$2"
  local uid
  uid="$(id -u "$name")"
  ensure_init_system
  if [[ "$INIT_SYSTEM" == systemd* ]] && command -v systemd-run >/dev/null 2>&1 \
    && sudo -u "$name" XDG_RUNTIME_DIR="/run/user/$uid" systemctl --user show --property=Version >/dev/null 2>&1; then
    sudo -u "$name" XDG_RUNTIME_DIR="/run/user/$uid" \
      systemd-run --user --scope --quiet --collect \
      --slice="$BUILD_SLICE" \
      --property="MemoryHigh=$BUILD_MEMORY_HIGH" \
      --property="MemoryMax=$BUILD_MEMORY_MAX" \
      bash -c "$build_cmd"
    return
  fi
  if [[ "$INIT_SYSTEM" != systemd* ]]; then
    if _openrc_build_cgroup_supported; then
      local rc=0
      _OPENRC_BUILD_CGROUP_SETUP_COMPLETE=false
      _run_tenant_build_cgroup "$name" "$build_cmd" || rc=$?
      if [[ "$_OPENRC_BUILD_CGROUP_SETUP_COMPLETE" == true ]]; then
        return "$rc"
      fi
    fi
    say "cgroup v2 bounding unavailable for $name build; running nice-only" >&2
  fi
  sudo -u "$name" nice -n 10 bash -c "$build_cmd"
}

# Shell command (run as the tenant) that builds one cargo root of the tenant
# checkout, wrapped in scripts/vendor-artifact-guard.sh. cargo never re-checks
# vendored crates, so a crate patched in place at the same version (the WI#292
# rig-core patch) would otherwise be linked from the tenant's pre-patch
# artifacts: upgrade-tenant failed with E0599 while CI, building from scratch,
# passed. The guard is the target-dir counterpart of the container config
# hashes in 00-common.sh: before the build it cleans crates whose recorded
# checksum digest changed, and after a successful build it records the
# digests (a failed record only makes the next build re-check, so it does not
# fail the build). Checkouts that predate the guard build unguarded.
_vendor_guarded_cargo_build() {  # <repo> <cargo-root> [extra cargo build args...]
  local repo="$1" root="$2"
  shift 2
  local guard="$repo/scripts/vendor-artifact-guard.sh"
  local guard_args="--manifest-dir '$root' --profile '$PROFILE'"
  local build="cargo build --profile '$PROFILE' -j$BUILD_JOBS${*:+ $*}"
  printf "cd '%s' && if [ -f '%s' ]; then bash '%s' %s && %s && { bash '%s' %s --record || true; }; else %s; fi" \
    "$root" "$guard" "$guard" "$guard_args" "$build" "$guard" "$guard_args" "$build"
}

# WI#527: which build stages a `build_tenant` run has completed. Recorded to a
# per-tenant file rather than a shell array because the upgrade path runs
# build_tenant inside a captured subshell (to keep errexit and return a status)
# and the external wrapper (ic/scripts/upgrade-tenant.sh) is a separate process
# that must classify the same failure. build_tenant starts the file with a
# "start" sentinel and appends one line per completed stage. Stage names:
# daemon, bridge, wasm. Callers use this to decide whether an in-place restart
# would start the NEW daemon binary, instead of parsing error prose (run-287
# SX-1/SX-4). Worker lanes are never built after the stop: they are built to
# candidate tags before it and recorded separately (see
# TENANT_CANDIDATE_LANES_FILE), so a post-stop stage record never names a lane
# (run-294 TJ-14).
#
# run-291 TD-2: marker files live in the root-owned 0700 lifecycle lock
# directory, NOT in the tenant-writable state directory. Root truncating or
# appending a file inside tenant-writable space follows tenant symlinks (WI#446
# class), so the markers are kept root-owned alongside the build lock.
_tenant_marker_dir() {
  printf '%s' "${TENANT_LIFECYCLE_LOCK_DIR:-${LUNARWING_MT_LOCK_ROOT:-/run/lunarwing/mt-admin}/locks}"
}

tenant_build_stage_file() {
  printf '%s' "${LUNARWING_MT_BUILD_STAGE_FILE:-$(_tenant_marker_dir)/$1-build-stages}"
}

tenant_candidate_lanes_file() {
  printf '%s' "${LUNARWING_MT_CANDIDATE_LANES_FILE:-$(_tenant_marker_dir)/$1-candidate-lanes}"
}

tenant_candidate_sandbox_file() {
  printf '%s' "${LUNARWING_MT_CANDIDATE_SANDBOX_FILE:-$(_tenant_marker_dir)/$1-candidate-sandbox}"
}

tenant_sandbox_image_status_file() {
  printf '%s' "${LUNARWING_MT_SANDBOX_IMAGE_STATUS_FILE:-$(_tenant_marker_dir)/$1-sandbox-image-status}"
}

tenant_xmpp_bridge_build_file() {
  if [[ -n "${LUNARWING_MT_XMPP_BRIDGE_BUILD_FILE:-}" ]]; then
    printf '%s' "$LUNARWING_MT_XMPP_BRIDGE_BUILD_FILE"
    return 0
  fi
  # Read the directory override live rather than through the global mt-admin
  # computed at source time: harnesses export it after sourcing mt-admin, and a
  # root harness run must never write the real host record directory (MR !2941
  # review ARZ-6).
  printf '%s/%s-xmpp-bridge-build' \
    "${LUNARWING_MT_XMPP_BRIDGE_BUILD_DIR:-${XMPP_BRIDGE_BUILD_DIR:-/var/lib/lunarwing/xmpp-bridge-builds}}" "$1"
}

# WI#970: the commit string a bridge build from the tenant checkout embeds.
# `ic/build.rs` derives it the same way (short HEAD, `-dirty` when tracked
# files under ic/ differ), so recording it beside a successful build lets the
# post-start check compare against what was built instead of whatever HEAD
# happens to be when the tenant is started (ARE-2/ARE-4, MR !2908 review).
_tenant_xmpp_build_commit() {  # <tenant>; prints the short commit
  local name="$1" repo revision dirty
  repo="$(tenant_repo "$name")"
  revision="$(sudo -u "$name" git -c safe.directory="$(tenant_lw_root "$name")" \
    -C "$repo" rev-parse --short=8 HEAD 2>/dev/null)" || return 1
  [[ "$revision" =~ ^[0-9a-f]{8,}$ ]] || return 1
  dirty="$(sudo -u "$name" git -c safe.directory="$(tenant_lw_root "$name")" \
    -C "$repo" status --porcelain --untracked-files=no -- . 2>/dev/null)" || return 1
  if [[ -n "$dirty" ]]; then revision+="-dirty"; fi
  printf '%s\n' "$revision"
}

# Whether the bridge source in the tenant checkout reports version and build
# commit on /v1/status (WI#970). A checkout that predates the fields builds a
# bridge that cannot answer them, and must not be held to them (ARE-1).
#
# The source is tenant-writable, so it is read through
# tenant_read_regular_file_bounded: a symlink, FIFO or device at the path is
# refused as the tenant rather than followed by root (MR !2926 review ARQ-3).
# The match is on the two tokens, not one exact formatted line, so rustfmt
# churn or a rewrapped call does not silently downgrade a build that does
# report its identity (ARQ-2).
_tenant_xmpp_checkout_reports_identity() {  # <tenant>
  local source text
  source="$(tenant_repo "$1")/bridges/xmpp-bridge/src/main.rs"
  text="$(tenant_read_regular_file_bounded "$1" "$source" 4194304 5 2>/dev/null)" || return 1
  grep -q 'build_commit:' <<<"$text" \
    && grep -q 'build_info::COMMIT' <<<"$text"
}

# Record what the bridge build just embedded, right after it succeeds, while
# the checkout still matches the build. The post-start verification reads this
# instead of re-deriving the expected commit from a checkout that an upgrade
# may already have moved. The record is root-owned in persistent host state
# (umask 077, directory 0700), so a reboot does not lose it (ARQ-1).
_record_tenant_xmpp_bridge_build() {  # <tenant>
  local name="$1" commit identity=no file dir
  commit="$(_tenant_xmpp_build_commit "$name")" || return 1
  if _tenant_xmpp_checkout_reports_identity "$name"; then identity=yes; fi
  file="$(tenant_xmpp_bridge_build_file "$name")"
  dir="$(dirname -- "$file")"
  # mkdir -p stays outside umask 077: a 0700 /var/lib/lunarwing would block
  # tenants from reaching the 0755 voice-models tree below it (see
  # _store_container_hash in 00-common.sh).
  mkdir -p -- "$dir" 2>/dev/null && chmod 0700 -- "$dir" 2>/dev/null || return 1
  (umask 077 && printf 'commit=%s\nidentity=%s\n' "$commit" "$identity" >"$file") 2>/dev/null
}

_record_sandbox_image_status() {  # <tenant> <status>
  _ensure_marker_dir
  printf '%s\n' "$2" >"$(tenant_sandbox_image_status_file "$1")"
}

clear_sandbox_image_status() {  # <tenant>
  rm -f "$(tenant_sandbox_image_status_file "$1")"
}

report_retained_sandbox_image() {  # <tenant>
  local name="$1" file status
  file="$(tenant_sandbox_image_status_file "$name")"
  status="$(cat "$file" 2>/dev/null || true)"
  [[ "$status" == previous ]] || { clear_sandbox_image_status "$name"; return 0; }
  say "WARNING: sandbox image: tenant '$name' remains on the previous $SANDBOX_IMAGE_TAG because no candidate was promoted. Recovery: sudo $0 build-sandbox-image $name && sudo $0 start-tenant $name" >&2
  clear_sandbox_image_status "$name"
}

# Ensure the root-owned marker directory exists and is safe (root:root 0700).
# Callers must run as root; the dir is shared with the lifecycle lock path.
# run-294 TJ-4: same hardened sequence as the lifecycle lock directory in
# 00-common.sh. `[[ -d ]] || install -d` follows a symlink planted in a
# world-writable /run/lock and then truncates/appends through it (WI#446 class);
# this helper is reached without the lifecycle lock by build-tenant, build-all,
# build-worker-candidates, promote-worker-images and reset-build-stage.
_ensure_marker_dir() {
  local dir
  dir="$(_tenant_marker_dir)"
  # WI#762: assert before creating; install -d re-owns a foreign directory and
  # hides who made it.
  _lw_lock_dir_prepare "$dir" 700
}

_build_stage_log_path() {  # <name>
  local path
  path="$(tenant_build_stage_file "$1")"
  _ensure_marker_dir
  printf '%s' "$path"
}

# Start a fresh per-run stage file. The literal "start" sentinel keeps "nothing
# built yet" distinguishable from "marker unreadable" (run-294 TJ-9).
_reset_build_stage_file() {  # <name>
  local path
  path="$(_build_stage_log_path "$1")"
  : >"$path"
  printf 'start\n' >>"$path"
}

_record_build_stage() {  # <name> <stage>
  printf '%s\n' "$2" >>"$(_build_stage_log_path "$1")"
}

# WI#527: the last stage a build_tenant run completed for <name>:
# "daemon", "bridge", "wasm", or "none" when nothing completed (worker lanes are
# pre-stop candidates and never appear here).
# A missing or existing-but-unreadable marker reports "unknown" so the external
# wrapper fails closed instead of restarting a possibly-new binary (run-294 TJ-9,
# run-300 TO-7: a missing marker used to read as "none", the one fail-open shape
# left on the wrapper path).
upgrade_last_completed_stage() {  # <name>
  local file last=""
  file="$(tenant_build_stage_file "$1")"
  [[ -e "$file" ]] || { printf 'unknown'; return 0; }
  last="$(grep -v '^[[:space:]]*$' "$file" 2>/dev/null | tail -n 1 || true)"
  case "$last" in
    start) printf 'none' ;;
    "") printf 'unknown' ;;
    *) printf '%s' "$last" ;;
  esac
}

# WI#527: tri-state view of the daemon stage for convergence (run-294 TJ-9).
# "none"    — the marker exists and this run has not reached the daemon stage.
# "built"   — the run built (and therefore left on disk) the new binary.
# "unknown" — the marker is missing or unreadable; treated as past the daemon so
#             a recording failure after cargo replaced the binary can never be
#             reported as "restored to the previous build".
upgrade_daemon_stage_state() {  # <name>
  local file
  file="$(tenant_build_stage_file "$1")"
  [[ -e "$file" ]] || { printf 'unknown'; return 0; }
  if grep -qx 'daemon' "$file" 2>/dev/null; then
    printf 'built'
  elif grep -q '[^[:space:]]' "$file" 2>/dev/null; then
    printf 'none'
  else
    printf 'unknown'
  fi
}

# WI#1283: which phase of stop_tenant_for_upgrade this run reached. A nonzero
# exit from that boundary used to mean "the stop may already have happened", so
# a refused pre-stop prerequisite (DarkIRC migration-ready, opencode2 builder
# floor, LunarDepth preflight) reached recovery code that restored worker images
# and started a tenant mt-admin never stopped. The marker is recorded by the
# boundary itself and read back by the wrapper.
#
# Same root-owned 0700 marker directory as the build-stage file (run-291 TD-2):
# the tenant must not be able to forge or erase the phase of a stop.
tenant_stop_phase_file() {
  printf '%s' "${LUNARWING_MT_STOP_PHASE_FILE:-$(_tenant_marker_dir)/$1-stop-phase}"
}

# Append the decision before returning a refusal or calling stop_tenant.
_record_stop_phase() {  # <name> <phase>
  printf '%s\n' "$2" >>"$(tenant_stop_phase_file "$1")"
}

# A wrapper attempt can fail before this reset. Tag its marker so the wrapper
# can distinguish that failure from a previous attempt's pre-stop refusal.
_reset_stop_phase_file() {  # <name>
  local path
  path="$(tenant_stop_phase_file "$1")" || return 1
  if [[ -n "${LUNARWING_MT_STOP_ATTEMPT:-}" ]]; then
    printf 'attempt=%s\nstart\n' "$LUNARWING_MT_STOP_ATTEMPT" >"$path"
  else
    printf 'start\n' >"$path"
  fi
}

# An operator can read the latest attempt. The wrapper may only use its own.
# Accept only sequences the boundary writes, including an early exit at start.
upgrade_last_stop_phase() {  # <name>
  local file record attempt="${LUNARWING_MT_STOP_ATTEMPT:-}"
  file="$(tenant_stop_phase_file "$1")"
  if [[ ! -f "$file" ]] || ! record="$(cat -- "$file" 2>/dev/null)" \
    || [[ -n "$attempt" && "$record" != "attempt=$attempt"$'\n'* ]]; then
    printf 'unknown'
    return 0
  fi
  if [[ "$record" == attempt=*$'\n'* ]]; then
    record="${record#*$'\n'}"
  fi
  case "$record" in
    start) printf 'start' ;;
    $'start\nrefused') printf 'refused' ;;
    $'start\nstarted') printf 'started' ;;
    *) printf 'unknown' ;;
  esac
}

# WI#527: worker lanes built to candidate tags before the stop, oldest first.
upgrade_candidate_lanes() {  # <name>
  local file
  file="$(tenant_candidate_lanes_file "$1")"
  [[ -r "$file" ]] || return 0
  grep -v '^[[:space:]]*$' "$file" 2>/dev/null || true
}

build_tenant() {
  local name="$1"
  local with_wasm="${2:-false}"
  local with_pebble="${3:-false}"
  local with_opencode="${4:-false}"
  local with_kimi="${5:-false}"
  local with_toolchains="${6:-false}"
  local require_wasm="${7:-false}"
  local with_opencode2="${8:-false}"
  local with_lunardepth="${9:-false}"
  local repo
  repo="$(tenant_repo "$name")"

  # WI#527: stage markers are per-run; an empty file means "nothing built yet".
  # TD-11: truncate inside the build lock so a concurrent build-tenant or
  # build-all cannot blank another run's markers mid-build.
  _ensure_marker_dir
  if [[ "$require_wasm" == "true" && "$with_wasm" != "true" ]]; then
    die "--require-wasm requires --with-wasm"
  fi

  [[ -d "$repo" ]] || die "repo not found at $repo; run add-tenant first"

  say "acquiring build lock (only one tenant builds at a time) ..."
  local build_lock_fd build_rc=0
  _lw_lock_open_fd "$BUILD_LOCK" build_lock_fd
  (
    flock -x 200
    # Fresh per-run marker ("start" = nothing built yet, distinguishable from an
    # unreadable marker; run-294 TJ-9).
    _reset_build_stage_file "$name"

    local cargo_env="if [ -f \"\$HOME/.cargo/env\" ]; then . \"\$HOME/.cargo/env\"; else export PATH=\"\$HOME/.cargo/bin:\$PATH\"; fi;"

    say "building lunarwing for $name ..."
    _run_tenant_build "$name" "$cargo_env $(_vendor_guarded_cargo_build "$repo" "$repo" --bin lunarwing)" \
      || die "lunarwing build failed for $name"
    _record_build_stage "$name" daemon

    # WI#970 (MR !2926 review ARQ-1): delete any record from an earlier build
    # before this one starts. A removed record cannot outlive the binary it
    # described when the build or the record step fails, and the post-start
    # check then falls back to the checkout HEAD instead of trusting a stale
    # commit.
    rm -f -- "$(tenant_xmpp_bridge_build_file "$name")"
    say "building xmpp-bridge for $name ..."
    _run_tenant_build "$name" "$cargo_env $(_vendor_guarded_cargo_build "$repo" "$repo/bridges/xmpp-bridge")" \
      || die "xmpp-bridge build failed for $name"
    _record_build_stage "$name" bridge
    _record_tenant_xmpp_bridge_build "$name" \
      || say "WARNING: could not record the xmpp-bridge build identity for '$name'; start-tenant will compare against the checkout HEAD instead" >&2

    if [[ "$with_wasm" == "true" ]]; then
      if ensure_tenant_wasm_toolchain "$name"; then
        say "building WASM extensions for $name ..."
        local wasm_build_ok="true"
        if ! _run_tenant_build "$name" "$cargo_env cd '$repo' && CARGO_BUILD_JOBS=$BUILD_JOBS bash scripts/build-wasm-extensions.sh"; then
          if [[ "$require_wasm" == "true" ]]; then
            die "WASM extension build failed for $name; refusing to install stale artifacts"
          fi
          say "WARNING: WASM extension build reported errors for $name (some extensions may be missing; re-run '$0 build-tenant $name --with-wasm' after fixing)" >&2
          wasm_build_ok="false"
        fi

        if [[ "$wasm_build_ok" == "true" ]]; then
          say "installing WASM extensions for $name ..."
          install_wasm_tenant "$name" built
          _record_build_stage "$name" wasm
        else
          say "WARNING: skipping WASM install for $name; existing installed artifacts were preserved" >&2
        fi
      else
        if [[ "$require_wasm" == "true" ]]; then
          die "WASM toolchain incomplete for $name; refusing to continue upgrade"
        fi
        say "WARNING: skipping WASM build for $name (toolchain incomplete — see above)" >&2
      fi
    fi

    say "build complete for $name"
    say ""
    say "Reminder: set your LLM provider API key (if applicable to your backend) in $(tenant_env_dir "$name")/lunarwing.env"
    say "  e.g.  LLM_API_KEY=sk-..."
  ) 200>&"$build_lock_fd" || build_rc=$?
  eval "exec $build_lock_fd>&-"
  ((build_rc == 0)) || return "$build_rc"

  if [[ "$with_pebble" == "true" ]]; then
    say ""
    say "=== Building pebble worker image ==="
    build_pebble_worker "false" "$with_toolchains" "$(tenant_lw_root "$name")"
  fi

  if [[ "$with_opencode" == "true" ]]; then
    say ""
    say "=== Building opencode worker image ==="
    build_opencode_worker "false" "$with_toolchains" "$(tenant_lw_root "$name")"
  fi

  if [[ "$with_kimi" == "true" ]]; then
    say ""
    say "=== Building kimi worker image ==="
    build_kimi_worker "false" "$with_toolchains" "" "$(tenant_lw_root "$name")"
  fi

  if [[ "$with_opencode2" == "true" ]]; then
    say ""
    say "=== Building opencode2 worker image ==="
    build_opencode2_worker "false" "$with_toolchains" "$(tenant_lw_root "$name")"
  fi

  if [[ "$with_lunardepth" == "true" ]]; then
    say ""
    say "=== Building and verifying LunarDepth worker image ==="
    build_lunardepth_worker "false" "$with_toolchains" "$(tenant_lw_root "$name")"
  fi

  # After a rebuild, the tenant will be restarted with the new binary. If the
  # tenant has LUNARWING_OWNER_ID but still has orphaned 'default'-scoped DB
  # data (e.g. upgrading from a pre-owner-id version), auto-migrate so the
  # new binary doesn't lose access to existing conversations and memory.
  local env_path
  env_path="$(tenant_env_dir "$name")/lunarwing.env"
  if grep -q '^LUNARWING_OWNER_ID=' "$env_path" 2>/dev/null && _owner_scope_needs_migration "$name"; then
    say ""
    say "--- Auto-migrating owner scope ---"
    migrate_owner_scope "$name" || say "WARNING: owner-scope migration failed (run 'migrate-owner-scope $name' manually)"
  fi
}

# ── WI#527: pre-stop candidate worker images ─────────────────────────────────
# The upgrade path builds every selected worker image to a per-run candidate tag
# WHILE the tenant still runs, then stops, rebuilds the daemon, and promotes the
# candidates only after every selected lane succeeded (run-287 SX-2). Image
# builds never needed the tenant down; building them before the stop means a
# lane build failure leaves the tenant running on its untouched :latest images.
# Promotion is a retag of the already-built image, so a promote failure is still
# recoverable by re-running it.

# Candidate image tag suffix for this upgrade run. Uses a per-tenant tag
# (wi527-<tenant>) rather than a filesystem path so the result is a valid image
# reference — a tag cannot contain '/' (run-291 TD-1). One per upgrade attempt;
# re-runs replace it via the promote/cleanup cycle.
_upgrade_candidate_tag_suffix() {  # <tenant>
  printf 'wi527-%s' "$1"
}

# Full candidate image reference for <lane> on <tenant>. Built by
# build_candidate_worker, promoted by promote_candidate_workers, removed by
# cleanup_candidate_workers — all share this one helper (run-291 TD-1).
upgrade_candidate_image_ref() {  # <tenant> <lane>
  printf 'lunarwing-worker-%s:%s' "$2" "$(_upgrade_candidate_tag_suffix "$1")"
}

# Validate a lane name against the fixed set (run-291 TD-2: lane names flow into
# podman tag/rmi and must not be attacker-controlled). Returns non-zero instead
# of dying so callers iterating the lane file can skip a bad line and keep
# converging (run-294 TJ-10).
_upgrade_validate_lane() {  # <lane>
  case "$1" in
    pebble|opencode|kimi|opencode2|lunardepth) return 0 ;;
    *)
      say "WARNING: ignoring unknown worker lane '$1'" >&2
      return 1
      ;;
  esac
}

# Build <lane>'s image to this run's candidate tag and record it.
# Usage: build_candidate_worker <tenant> <lane> <with_toolchains> [release_ref] [selected_commit]
build_candidate_worker() {
  local name="$1" lane="$2" with_toolchains="${3:-false}" release_ref="${4:-}" selected_commit="${5:-}"
  local lw_root tag rc=0 profile
  _upgrade_validate_lane "$lane" || die "unknown worker lane '$lane'"
  ensure_container_runtime
  lw_root="$(tenant_lw_root "$name")"
  # LUNARWING_WORKER_IMAGE_TAG is the tag alone: every builder names its output
  # worker_image_ref <lane> = lunarwing-worker-<lane>:<tag>, which is exactly
  # upgrade_candidate_image_ref, the ref promote and cleanup use. Passing that
  # full ref here built "lunarwing-worker-<lane>:lunarwing-worker-<lane>:wi527-
  # <tenant>", an invalid reference, so every upgrade with a worker lane failed.
  tag="$(_upgrade_candidate_tag_suffix "$name")"
  # run-294 TJ-6: the upgrade used to rebuild pebble slim unconditionally. The
  # image carries its build profile as a label (pebble4lunarwing/Dockerfile), so
  # a candidate keeps the profile of the :latest it will replace instead of
  # silently downgrading a fat (--with-toolchains) image.
  if [[ "$lane" == pebble && "$with_toolchains" != true ]]; then
    profile="$(_worker_toolchain_profile pebble)"
    with_toolchains="$profile"
  fi
  case "$lane" in
    pebble)    LUNARWING_WORKER_IMAGE_TAG="$tag" build_pebble_worker "false" "$with_toolchains" "$lw_root" "$release_ref" "$selected_commit" || rc=$? ;;
    opencode)  LUNARWING_WORKER_IMAGE_TAG="$tag" build_opencode_worker "false" "$with_toolchains" "$lw_root" "$release_ref" "$selected_commit" || rc=$? ;;
    kimi)      LUNARWING_WORKER_IMAGE_TAG="$tag" build_kimi_worker "false" "$with_toolchains" "" "$lw_root" "$release_ref" "$selected_commit" || rc=$? ;;
    opencode2) LUNARWING_WORKER_IMAGE_TAG="$tag" build_opencode2_worker "false" "$with_toolchains" "$lw_root" "$release_ref" "$selected_commit" || rc=$? ;;
    lunardepth) LUNARWING_WORKER_IMAGE_TAG="$tag" build_lunardepth_worker "false" "$with_toolchains" "$lw_root" "$release_ref" "$selected_commit" || rc=$? ;;
  esac
  [[ "$rc" -eq 0 ]] || return "$rc"
  _ensure_marker_dir
  printf '%s\n' "$lane" >>"$(tenant_candidate_lanes_file "$name")"
}

# The toolchain profile of a lane's current :latest image ("true" for a fat
# image). Anything unreadable or unlabelled is slim, matching the Dockerfile
# default and pre-label images.
_worker_toolchain_profile() {  # <lane>
  local latest
  latest="$(worker_image_ref "$1" latest)"
  [[ -n "${CONTAINER_RT:-}" ]] || return 0
  local profile
  profile="$("$CONTAINER_RT" image inspect \
    --format '{{ index .Config.Labels "org.opencontainers.image.toolchain-profile" }}' \
    "$latest" 2>/dev/null || true)"
  [[ "$profile" == true ]] && printf 'true'
  # run-300 TO-8: every current caller uses this in a `||` context, but a
  # profile helper must not report failure just because the image is slim.
  return 0
}

upgrade_candidate_sandbox_image_ref() {  # <tenant>
  printf 'lunarwing-sandbox:%s' "$(_upgrade_candidate_tag_suffix "$1")"
}

_prepare_sandbox_image_source() {  # <tenant> [release ref] [selected commit]
  local source_root release_ref="${2:-}" selected_commit="${3:-}"
  source_root="$(tenant_lw_root "$1")"
  _prepare_worker_build_source "$source_root" ic/docker "$release_ref" sandbox.Dockerfile "$selected_commit"
  SANDBOX_IMAGE_BUILD_SOURCE_ROOT="$WORKER_BUILD_SOURCE_ROOT/ic"
  [[ -z "$WORKER_BUILD_ARCHIVE_ROOT" ]] || _worker_build_context_begin
}

ensure_sandbox_image_current_from_tenant() {  # <tenant> [policy] [release ref] [selected commit]
  local name="$1" policy="${2:-$SANDBOX_IMAGE_POLICY}"
  local release_ref="${3:-${LUNARWING_MT_UPGRADE_RELEASE_REF:-}}" selected_commit="${4:-${LUNARWING_MT_UPGRADE_SELECTED_COMMIT:-}}"
  local rc=0 source_root revision dirty
  validate_sandbox_image_policy "$policy"
  tenant_uses_managed_sandbox_image "$name" || return 0
  [[ "$policy" != never ]] || return 0
  if [[ -z "$selected_commit" ]]; then
    selected_commit="$(git -C "$LUNARWING_ROOT" rev-parse --verify "${release_ref:-HEAD}^{commit}")" \
      || die "cannot resolve operator checkout revision for sandbox image build"
  fi
  source_root="$(tenant_lw_root "$name")"
  revision="$(_worker_source_git "$source_root" rev-parse --verify HEAD 2>/dev/null)" || revision=""
  if [[ "$revision" =~ ^[0-9a-f]{40}$ && "$revision" != "$selected_commit" ]]; then
    dirty="$(_worker_source_git "$source_root" status --porcelain --untracked-files=all -- ic/docker)" \
      || dirty="unverified"
    if [[ -z "$dirty" ]] \
        && git -C "$LUNARWING_ROOT" merge-base --is-ancestor "$revision" "$selected_commit"; then
      say "sandbox image not rebuilt: tenant '$name' is behind the operator checkout ($revision -> $selected_commit)" >&2
      return 2
    fi
  fi
  _prepare_sandbox_image_source "$name" "$release_ref" "$selected_commit"
  ensure_sandbox_image_current "$name" "$policy" "$SANDBOX_IMAGE_BUILD_SOURCE_ROOT" || rc=$?
  _worker_build_context_finish || return 1
  [[ "$rc" -eq 0 ]] || return 1
  clear_sandbox_image_status "$name"
  return 0
}

build_candidate_sandbox_image() {  # <tenant> <policy> [release ref] [selected commit]
  local name="$1" policy="$2" release_ref="${3:-}" selected_commit="${4:-}"
  local runtime candidate_ref marker build_rc=0
  _ensure_marker_dir
  marker="$(tenant_candidate_sandbox_file "$name")"
  : >"$marker"
  validate_sandbox_image_policy "$policy"
  tenant_uses_managed_sandbox_image "$name" || return 0
  [[ "$policy" != never ]] || return 0
  _prepare_sandbox_image_source "$name" "$release_ref" "$selected_commit"
  if [[ "$policy" == auto ]] \
      && ! sandbox_image_build_required "$name" "$SANDBOX_IMAGE_BUILD_SOURCE_ROOT"; then
    say "sandbox image $SANDBOX_IMAGE_TAG already matches its Dockerfile and Debian snapshot"
    _worker_build_context_finish
    return 0
  fi
  runtime="$(sandbox_container_runtime "$name")" || return 1
  candidate_ref="$(upgrade_candidate_sandbox_image_ref "$name")"
  say ""
  say "=== Building managed sandbox candidate image (tenant still running) ==="
  build_sandbox_image "$name" "$candidate_ref" "$SANDBOX_IMAGE_BUILD_SOURCE_ROOT" || build_rc=$?
  _worker_build_context_finish || return 1
  if [[ "$build_rc" -ne 0 ]]; then
    "$runtime" rmi "$candidate_ref" >/dev/null 2>&1 || true
    return "$build_rc"
  fi
  printf '%s\n' "$runtime" >"$marker"
}

# Build every selected lane's candidate image, recording each success. Fails at
# the first failing worker lane with that lane named, leaving the tenant untouched.
# A sandbox candidate failure is non-fatal and leaves :latest untouched.
# Usage: build_candidate_workers <tenant> <with_opencode> <with_kimi> <with_opencode2> [with_pebble] [with_toolchains] [release_ref] [with_lunardepth] [sandbox_policy] [selected_commit]
build_candidate_workers() {
  local name="$1" with_opencode="$2" with_kimi="$3" with_opencode2="$4"
  local with_pebble="${5:-false}" with_toolchains="${6:-false}" release_ref="${7:-}" with_lunardepth="${8:-false}"
  local sandbox_policy="${9:-$SANDBOX_IMAGE_POLICY}" selected_commit="${10:-}"
  local lane
  local -a selected_lanes=()
  for lane in pebble opencode kimi opencode2 lunardepth; do
    case "$lane" in
      pebble)    [[ "$with_pebble" == true ]] || continue ;;
      opencode)  [[ "$with_opencode" == true ]] || continue ;;
      kimi)      [[ "$with_kimi" == true ]] || continue ;;
      opencode2) [[ "$with_opencode2" == true ]] || continue ;;
      lunardepth) [[ "$with_lunardepth" == true ]] || continue ;;
    esac
    selected_lanes+=("$lane")
  done
  # WI#1138: refuse an unsatisfiable ssh gate before touching any state, so the
  # operator learns the target is a dead zone in seconds rather than after a
  # full candidate build of every lane that happens to come first.
  worker_ssh_gate_preflight "$name" "$selected_commit" "${selected_lanes[@]}"
  _ensure_marker_dir
  : >"$(tenant_candidate_lanes_file "$name")"
  : >"$(tenant_candidate_sandbox_file "$name")"
  clear_sandbox_image_status "$name"
  # run-300 TO-3: a new run must not inherit a prior run's pre-promotion ids, or
  # a later failed run could "restore" a lane to an image this run never had.
  clear_promote_rollback "$name"
  for lane in "${selected_lanes[@]}"; do
    say ""
    say "=== Building $lane worker candidate image (tenant still running) ==="
    build_candidate_worker "$name" "$lane" "$with_toolchains" "$release_ref" "$selected_commit" \
      || die "$lane worker image candidate build failed; tenant '$name' has not been stopped"
  done
  if ! ( build_candidate_sandbox_image "$name" "$sandbox_policy" "$release_ref" "$selected_commit" ); then
    _record_sandbox_image_status "$name" previous
    say "WARNING: managed sandbox candidate failed; keeping the previous $SANDBOX_IMAGE_TAG and continuing the upgrade. Recovery: sudo $0 build-sandbox-image $name && sudo $0 start-tenant $name" >&2
  fi
  return 0
}

# Promote every recorded candidate lane to :latest. Idempotent and re-runnable.
# TD-4: record old :latest image IDs before promoting and re-tag them on
# failure; skip a lane whose :latest already equals its candidate; update the
# lane file per lane so a re-run only promotes what remains. Only a successful
# candidate build is ever promoted, so a failed run can never leave :latest
# pointing at a partial image.
#
# run-294 TJ-5: the rollback record appends one line per lane and keeps the
# FIRST pre-promotion id, so re-running after a mid-promote die never rewrites
# the record with an already-promoted candidate. run-300 TO-2: it is NOT removed
# by a successful promote — the new :latest tags are only safe to keep once the
# whole upgrade finished, so the removal happens there (or in
# restore_promoted_workers, which consumes it on a rollback).
#
# Old :latest IDs are recorded to $(_tenant_marker_dir)/$name-promote-rollback
# so upgrade_converge_after_failure (a separate invocation) can restore them
# after a mid-promote die.
_promote_rollback_file() {  # <name>
  printf '%s/%s-promote-rollback' "$(_tenant_marker_dir)" "$1"
}

# run-300 TO-2: drop the pre-promotion record once the upgrade as a whole has
# succeeded (the wrapper, upgrade_tenant_locked). Never called by a promote.
clear_promote_rollback() {  # <name>
  rm -f "$(_promote_rollback_file "$1")"
}

# Append <lane>'s old and promoted image ids unless this run already recorded them.
_promote_rollback_record() {  # <name> <lane> <old_id> <promoted_id>
  local name="$1" lane="$2" old_id="$3" promoted_id="$4" file
  file="$(_promote_rollback_file "$name")"
  _ensure_marker_dir
  [[ -f "$file" ]] || : >"$file"
  awk -F'\t' -v lane="$lane" '$1 == lane { found = 1 } END { exit !found }' "$file" \
    || printf '%s\t%s\t%s\n' "$lane" "$old_id" "$promoted_id" >>"$file"
}

promote_candidate_sandbox_image() {  # <tenant>
  local name="$1" marker runtime candidate_ref candidate_id old_id
  marker="$(tenant_candidate_sandbox_file "$name")"
  runtime="$(cat "$marker" 2>/dev/null || true)"
  [[ -n "$runtime" ]] || return 0
  [[ "$runtime" == podman || "$runtime" == docker ]] \
    || die "candidate sandbox marker for '$name' names an invalid runtime"
  candidate_ref="$(upgrade_candidate_sandbox_image_ref "$name")"
  candidate_id="$("$runtime" image inspect --format '{{.Id}}' "$candidate_ref" 2>/dev/null || true)"
  if [[ -z "$candidate_id" ]]; then
    _record_sandbox_image_status "$name" previous
    say "WARNING: candidate image $candidate_ref is missing; leaving $SANDBOX_IMAGE_TAG unchanged and continuing the upgrade" >&2
    rm -f "$marker"
    return 0
  fi
  old_id="$("$runtime" image inspect --format '{{.Id}}' "$SANDBOX_IMAGE_TAG" 2>/dev/null || true)"
  if [[ "$old_id" == "$candidate_id" ]]; then
    say "$SANDBOX_IMAGE_TAG already at sandbox candidate, skipping"
  else
    [[ -z "$old_id" ]] || _promote_rollback_record "$name" sandbox "$old_id" "$candidate_id"
    if ! "$runtime" tag "$candidate_ref" "$SANDBOX_IMAGE_TAG"; then
      _record_sandbox_image_status "$name" previous
      say "WARNING: cannot promote $candidate_ref to $SANDBOX_IMAGE_TAG; leaving the previous image in place and continuing the upgrade" >&2
      return 0
    fi
    say "promoted $SANDBOX_IMAGE_TAG"
  fi
  rm -f "$marker"
  "$runtime" rmi "$candidate_ref" >/dev/null 2>&1 || true
  clear_sandbox_image_status "$name"
}

cleanup_candidate_sandbox_image() {  # <tenant>
  local name="$1" marker runtime candidate_ref
  marker="$(tenant_candidate_sandbox_file "$name")"
  runtime="$(cat "$marker" 2>/dev/null || true)"
  [[ -n "$runtime" ]] || return 0
  [[ "$runtime" == podman || "$runtime" == docker ]] || return 1
  candidate_ref="$(upgrade_candidate_sandbox_image_ref "$name")"
  "$runtime" rmi "$candidate_ref" >/dev/null 2>&1 || return 1
  rm -f "$marker"
}

restore_promoted_workers() {  # <name> — re-tag only tags this run still owns
  local name="$1" file lane old_id promoted_id current_id latest_ref runtime rc=0
  file="$(_promote_rollback_file "$name")"
  [[ -r "$file" ]] || return 0
  while IFS=$'\t' read -r lane old_id promoted_id; do
    [[ -n "$lane" && -n "$old_id" ]] || continue
    if [[ "$lane" == sandbox ]]; then
      runtime="$(sandbox_container_runtime "$name")" || { rc=1; continue; }
      latest_ref="$SANDBOX_IMAGE_TAG"
    else
      if ! _upgrade_validate_lane "$lane"; then rc=1; continue; fi
      runtime="$CONTAINER_RT"
      latest_ref="$(worker_image_ref "$lane" latest)"
    fi
    current_id="$("$runtime" image inspect --format '{{.Id}}' "$latest_ref" 2>/dev/null || true)"
    if [[ "$current_id" == "$old_id" ]]; then
      say "$latest_ref already at pre-promotion image $old_id"
      continue
    fi
    if [[ -z "$promoted_id" ]]; then
      say "WARNING: cannot safely roll back $latest_ref: rollback record has no promoted image ID" >&2
      rc=1
      continue
    fi
    if [[ "$current_id" != "$promoted_id" ]]; then
      say "WARNING: leaving $latest_ref unchanged during rollback: another promotion replaced $promoted_id with ${current_id:-no image}" >&2
      rc=1
      continue
    fi
    # TD-10: only claim a rollback when the re-tag actually succeeded (a pruned
    # old image must not be reported as restored).
    if "$runtime" tag "$old_id" "$latest_ref" >/dev/null 2>&1; then
      say "rolled back $latest_ref to $old_id"
    else
      say "WARNING: could not roll back $latest_ref to $old_id (old image may be pruned)" >&2
      rc=1
    fi
  done <"$file"
  [[ "$rc" -eq 0 ]] && rm -f "$file"
  return "$rc"
}

# WI#796: promotion retags an image in the ADMIN store only. The tenant picks
# an image up when start-tenant runs the lane starter, whose image-ID contract
# recreates the container — and any lane whose starter skipped or failed that
# path kept serving its pre-upgrade container while the upgrade finished green
# (derpy pebble: "Connection refused (os error 111)" on every build). This
# distributes each enabled lane's promoted image into the tenant's store and
# removes the bridge/task containers that still run a different image, so the
# start below rebuilds them from the new one. Idempotent: a lane already on the
# current image is left alone, and advisory failures never abort an upgrade.
upgrade_refresh_worker_containers() {  # <name>
  local name="$1" lane image current container running_image selection_error
  local -A refresh_workers=()
  # This is a new pass after promotion. Confirm every selection and OpenRC
  # pause before distributing the first image or stopping any supervisor.
  ensure_init_system || return 1
  if ! tenant_worker_selection "$name" refresh_workers selection_error "$INIT_SYSTEM"; then
    say "REFUSED: $selection_error; no worker container was refreshed for '$name'" >&2
    return 1
  fi
  ensure_container_runtime || return 1
  for lane in "${LUNARWING_MANAGED_WORKER_LANES[@]}"; do
    [[ "${refresh_workers[$lane]}" != false ]] || continue
    if [[ "${refresh_workers[$lane]}" == paused ]]; then
      say "$lane worker is intentionally stopped for $name; leaving its containers alone"
      continue
    fi
    image="$(worker_image_ref "$lane" latest)"
    if ! _ensure_tenant_image "$name" "$image"; then
      say "WARNING: $lane image $image is not available; its worker container stays on the previous image" >&2
      continue
    fi
    current="$(_ctr "$name" image inspect -f '{{.Id}}' "$image" 2>/dev/null || true)"
    [[ -n "$current" ]] || continue
    for container in "lunarwing-${lane}-${name}" "$(worker_task_container_name "$lane" "$name")"; do
      running_image="$(_ctr_inspect "$name" -f '{{.Image}}' "$container" 2>/dev/null || true)"
      [[ -n "$running_image" ]] || continue
      [[ "$running_image" != "$current" ]] || continue
      if [[ "$INIT_SYSTEM" == systemd && "$MT_ROOTLESS" == "true" ]] && podman_supports_quadlet; then
        # The Quadlet unit owns the container and Restart=on-failure would race
        # a bare rm; stop it first, as the config-change recreate path does.
        _systemctl_user "$name" stop "${container}.service" >/dev/null 2>&1 || true
      elif [[ "$INIT_SYSTEM" == openrc ]]; then
        # The babysitter can restart the old container while it still exists.
        # Stop supervision without changing the lane's desired state or runlevels.
        if ! _openrc_stop_service_if_installed "${container}-sup" >&2; then
          say "WARNING: could not stop OpenRC supervisor ${container}-sup; skipping removal of $container" >&2
          continue
        fi
      fi
      say "replacing $container: it does not run the upgraded $lane image"
      _ctr "$name" rm -f "$container" >/dev/null 2>&1 \
        || say "WARNING: could not remove $container for tenant '$name'; it stays on the previous image" >&2
    done
  done
  return 0
}

promote_candidate_workers() {  # <tenant>
  local name="$1" lane candidate_ref latest_ref old_id candidate_id
  local lanes_file rollback_file
  local -a lanes=()
  promote_candidate_sandbox_image "$name"
  lanes_file="$(tenant_candidate_lanes_file "$name")"
  mapfile -t lanes < <(upgrade_candidate_lanes "$name")
  if [[ "${#lanes[@]}" -eq 0 ]]; then
    say "no candidate worker images to promote for '$name'"
    return 0
  fi
  ensure_container_runtime
  _ensure_marker_dir
  rollback_file="$(_promote_rollback_file "$name")"
  [[ -f "$rollback_file" ]] || : >"$rollback_file"
  for lane in "${lanes[@]}"; do
    # run-294 TJ-1: resolve the path through the helper, never the bare env
    # override (production does not export it), and never concatenate an unset
    # variable under `set -u`.
    _upgrade_validate_lane "$lane" || die "candidate lane file for '$name' names an unknown lane"
    candidate_ref="$(upgrade_candidate_image_ref "$name" "$lane")"
    latest_ref="$(worker_image_ref "$lane" latest)"
    candidate_id="$("$CONTAINER_RT" image inspect --format '{{.Id}}' "$candidate_ref" 2>/dev/null || true)"
    old_id="$("$CONTAINER_RT" image inspect --format '{{.Id}}' "$latest_ref" 2>/dev/null || true)"
    # Skip if :latest already equals the candidate (already promoted).
    if [[ -n "$candidate_id" && "$old_id" == "$candidate_id" ]]; then
      say "$latest_ref already at candidate, skipping"
      continue
    fi
    if [[ -z "$candidate_id" ]]; then
      die "candidate image $candidate_ref is missing; cannot promote lane '$lane'"
    fi
    # TD-4: record the old :latest id before overwriting the tag (first wins).
    [[ -n "$old_id" ]] && _promote_rollback_record "$name" "$lane" "$old_id" "$candidate_id"
    "$CONTAINER_RT" tag "$candidate_ref" "$latest_ref" \
      || die "cannot promote $candidate_ref to $latest_ref"
    say "promoted $latest_ref"
    # TD-4: update the lane file per lane so a mid-loop failure is recoverable.
    grep -vx "$lane" "$lanes_file" >"$lanes_file.tmp" 2>/dev/null || true
    mv "$lanes_file.tmp" "$lanes_file"
    "$CONTAINER_RT" rmi "$candidate_ref" >/dev/null 2>&1 || true
  done
  : >"$lanes_file"
  # run-300 TO-2: the rollback record stays until the whole upgrade succeeds;
  # deleting it here made a later render/env/start failure report "restored"
  # while the new worker images stayed on :latest.
}

# ── Darkirc daemon build (shared, not per-tenant) ────────────────────────────

darkirc_validate_root_owned_directory() {
  local path="$1" rest component current="" owner mode
  [[ "$path" == /* && -d "$path" ]] || return 1
  rest="${path#/}"
  while [[ -n "$rest" ]]; do
    component="${rest%%/*}"
    [[ -n "$component" && "$component" != . && "$component" != .. ]] || return 1
    current="$current/$component"
    [[ -d "$current" && ! -L "$current" ]] || return 1
    owner="$(stat -c '%u' "$current" 2>/dev/null || true)"
    mode="$(stat -c '%a' "$current" 2>/dev/null || true)"
    [[ "$owner" == 0 && "$mode" =~ ^[0-7]+$ ]] || return 1
    (( (8#$mode & 0022) == 0 )) || return 1
    if [[ "$rest" == */* ]]; then rest="${rest#*/}"; else rest=""; fi
  done
}

darkirc_validate_clean_root_checkout() {
  local path="$1" expected_revision="${2:-}" revision dirty git_dir common_dir unsafe
  darkirc_validate_root_owned_directory "$path" || return 1
  revision="$(git -C "$path" rev-parse HEAD 2>/dev/null)" || return 1
  [[ -z "$expected_revision" || "$revision" == "$expected_revision" ]] || return 1
  dirty="$(git -C "$path" status --porcelain --untracked-files=all 2>/dev/null)" || return 1
  [[ -z "$dirty" ]] || return 1
  git_dir="$(git -C "$path" rev-parse --absolute-git-dir 2>/dev/null)" || return 1
  common_dir="$(git -C "$path" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || return 1
  for git_path in "$git_dir" "$common_dir"; do
    darkirc_validate_root_owned_directory "$git_path" || return 1
    unsafe="$(find "$git_path" -xdev \( -type l -o ! -user root -o -perm /022 \) -print -quit 2>/dev/null)" \
      || return 1
    [[ -z "$unsafe" ]] || return 1
  done
  ! git -C "$path" ls-tree -r "$revision" | grep -Eq '^(120000|160000) '
}

ensure_darkirc_build_user() {
  require_cmd useradd
  require_cmd passwd
  require_cmd setpriv
  if ! id "$DARKIRC_BUILD_USER" >/dev/null 2>&1; then
    useradd --system --no-create-home --home-dir "$DARKIRC_BUILD_HOME" \
      --shell "$(command -v nologin || printf '/sbin/nologin')" \
      --comment "LunarWing unprivileged build worker" "$DARKIRC_BUILD_USER"
  fi
  local build_uid build_gid build_groups account_home account_shell account_state
  build_uid="$(id -u "$DARKIRC_BUILD_USER")"
  build_gid="$(id -g "$DARKIRC_BUILD_USER")"
  build_groups="$(id -G "$DARKIRC_BUILD_USER")"
  account_home="$(getent passwd "$DARKIRC_BUILD_USER" | cut -d: -f6)"
  account_shell="$(getent passwd "$DARKIRC_BUILD_USER" | cut -d: -f7)"
  account_state="$(passwd -S "$DARKIRC_BUILD_USER" 2>/dev/null | awk '{print $2}')"
  [[ "$build_uid" -ne 0 && "$build_groups" == "$build_gid" \
    && "$account_home" == "$DARKIRC_BUILD_HOME" \
    && "$account_shell" == */nologin \
    && ( "$account_state" == L || "$account_state" == LK ) ]] \
    || die "DarkIRC build account must be locked, dedicated, and have no supplementary groups"
  DARKIRC_BUILD_GROUP="$(id -gn "$DARKIRC_BUILD_USER")"
  [[ ! -L "$DARKIRC_BUILD_HOME" && ( ! -e "$DARKIRC_BUILD_HOME" || -d "$DARKIRC_BUILD_HOME" ) ]] \
    || die "unsafe DarkIRC build home"
  install -d -o root -g root -m 0711 "$DARKIRC_BUILD_HOME"
  [[ "$(stat -c '%u:%a' "$DARKIRC_BUILD_HOME" 2>/dev/null)" == "0:711" ]] \
    || die "DarkIRC build home must be root-owned mode 0711"
}

darkirc_validate_build_artifact() {
  local artifact="$1" owner links
  [[ -f "$artifact" && ! -L "$artifact" && -x "$artifact" ]] || return 1
  owner="$(stat -c '%U' "$artifact" 2>/dev/null || true)"
  links="$(stat -c '%h' "$artifact" 2>/dev/null || true)"
  [[ "$owner" == "$DARKIRC_BUILD_USER" && "$links" == 1 ]]
}

darkirc_path_components_safe() {
  local path="$1" rest component current=""
  [[ "$path" == /* ]] || return 1
  rest="${path#/}"
  while [[ -n "$rest" ]]; do
    component="${rest%%/*}"
    [[ -n "$component" && "$component" != . && "$component" != .. ]] || return 1
    current="$current/$component"
    [[ ! -L "$current" ]] || return 1
    if [[ "$rest" == */* ]]; then rest="${rest#*/}"; else rest=""; fi
  done
}

darkirc_validate_root_executable() {
  local path="$1" mode owner links
  darkirc_path_components_safe "$path" || return 1
  darkirc_validate_root_owned_directory "$(dirname "$path")" || return 1
  [[ -f "$path" && ! -L "$path" && -x "$path" ]] || return 1
  mode="$(stat -c '%a' "$path" 2>/dev/null || true)"
  owner="$(stat -c '%u' "$path" 2>/dev/null || true)"
  links="$(stat -c '%h' "$path" 2>/dev/null || true)"
  [[ "$owner" == 0 && "$links" == 1 && "$mode" =~ ^[0-7]+$ ]] || return 1
  (( (8#$mode & 07022) == 0 ))
}

darkirc_current_helper_source_revision() {
  local revision
  revision="$(git -C "$LUNARWING_ROOT" rev-parse HEAD 2>/dev/null)" || return 1
  [[ "$revision" =~ ^[0-9a-f]{40}$ ]] || return 1
  printf '%s' "$revision"
}

# Publish the common tenant-side launcher atomically, outside the immutable
# three-file release. The launcher always execs the selector from the unit.
install_darkirc_config_exec() {
  local src="$SCRIPT_DIR/lunarwing-darkirc-exec.sh" dir tmp
  dir="$(dirname "$DARKIRC_CONFIG_EXEC")" || return 1
  [[ -f "$src" && ! -L "$src" ]] || return 1
  darkirc_validate_root_owned_directory "$(dirname "$dir")" || return 1
  if [[ ! -d "$dir" ]]; then
    mkdir -m 0755 -- "$dir" || return 1
  fi
  darkirc_validate_root_owned_directory "$dir" || return 1
  tmp="$(mktemp "$dir/.darkirc-exec.XXXXXX")" || return 1
  if ! install -o root -g root -m 0755 "$src" "$tmp" ||
      ! darkirc_validate_root_executable "$tmp" ||
      ! mv -fT -- "$tmp" "$DARKIRC_CONFIG_EXEC"; then
    rm -f -- "$tmp"
    return 1
  fi
}

install_darkirc_key_helper() {
  local archive_root cargo_home artifact source_revision
  require_cmd cargo
  require_cmd taskset
  require_cmd tar
  darkirc_validate_clean_root_checkout "$LUNARWING_ROOT" \
    || die "trusted LunarWing admin checkout must be root-owned, non-writable, and clean"
  source_revision="$(darkirc_current_helper_source_revision)" \
    || die "could not attest LunarWing helper source revision"
  ensure_darkirc_build_user
  [[ "$DARKIRC_KEY_HELPER_BUILD_ROOT" == /var/cache/lunarwing/* \
    && "$DARKIRC_KEY_HELPER_BUILD_ROOT" != *'/../'* \
    && ! -L "$DARKIRC_KEY_HELPER_BUILD_ROOT" ]] \
    || die "DarkIRC helper build root must be a safe /var/cache/lunarwing path"
  rm -rf -- "$DARKIRC_KEY_HELPER_BUILD_ROOT"
  install -d -o "$DARKIRC_BUILD_USER" -g "$DARKIRC_BUILD_GROUP" -m 0700 \
    "$DARKIRC_KEY_HELPER_BUILD_ROOT"
  archive_root="$DARKIRC_KEY_HELPER_BUILD_ROOT/source"
  install -d -o root -g root -m 0700 "$archive_root"
  git -C "$LUNARWING_ROOT" archive --format=tar HEAD | tar -x -C "$archive_root"
  chown -R "$DARKIRC_BUILD_USER:$DARKIRC_BUILD_GROUP" "$archive_root"
  cargo_home="$(mktemp -d "$DARKIRC_BUILD_HOME/cargo.XXXXXX")"
  install -d -o root -g root -m 0700 "$cargo_home/.cargo"
  chown -R "$DARKIRC_BUILD_USER:$DARKIRC_BUILD_GROUP" "$cargo_home"
  say "building trusted DarkIRC key helper as $DARKIRC_BUILD_USER ..."
  setpriv --reuid="$(id -u "$DARKIRC_BUILD_USER")" \
    --regid="$(id -g "$DARKIRC_BUILD_USER")" --clear-groups --no-new-privs -- \
    env -i HOME="$cargo_home" PATH="/usr/bin:/bin" CARGO_HOME="$cargo_home/.cargo" \
    CARGO_TARGET_DIR="$DARKIRC_KEY_HELPER_BUILD_ROOT" \
    taskset -c 0-7 cargo build --manifest-path "$archive_root/ic/Cargo.toml" \
      --release -j8 --bin lunarwing-darkirc-key-helper \
    || die "DarkIRC key helper build failed"
  darkirc_validate_clean_root_checkout "$LUNARWING_ROOT" \
    || die "DarkIRC helper build changed trusted LunarWing checkout"
  rm -rf -- "$cargo_home"
  artifact="$DARKIRC_KEY_HELPER_BUILD_ROOT/release/lunarwing-darkirc-key-helper"
  # Cargo hard-links release/<bin> to deps/<bin>-<hash> on capable filesystems,
  # so the artifact would have st_nlink=2 and fail validation. Copy over itself
  # to break the link (same bytes, fresh inode) before checking ownership.
  local unlinked="$DARKIRC_KEY_HELPER_BUILD_ROOT/release/.lunarwing-darkirc-key-helper.unlinked"
  cp -f "$artifact" "$unlinked" && mv -f "$unlinked" "$artifact"
  chown "$DARKIRC_BUILD_USER:$DARKIRC_BUILD_GROUP" "$artifact"
  darkirc_validate_build_artifact "$artifact" \
    || die "DarkIRC key helper artifact failed ownership validation"
  DARKIRC_HELPER_ARTIFACT="$artifact"
  DARKIRC_HELPER_SOURCE_REVISION="$source_revision"
}

write_darkirc_compatibility() {
  local release_dir="$1" release_id="$2" source_revision="$3" test_user="$4"
  local daemon_digest="$5" helper_digest="$6" helper_source_revision="$7"
  local tmp="$release_dir/attestation.json"
  require_cmd jq
  [[ "$source_revision" == "$DARKIRC_APPROVED_REV" ]] \
    || die "DarkIRC source revision is not approved for managed config"
  [[ "$helper_source_revision" =~ ^[0-9a-f]{40}$ ]] \
    || die "LunarWing helper source revision is invalid"
  darkirc_validate_root_executable "$release_dir/darkirc" \
    || die "staged DarkIRC daemon is unsafe"
  darkirc_validate_root_executable "$release_dir/lunarwing-darkirc-key-helper" \
    || die "staged DarkIRC key helper is unsafe"
  id "$test_user" >/dev/null 2>&1 || die "DarkIRC self-test user '$test_user' does not exist"
  jq -n --arg release "$release_id" --arg daemon "$daemon_digest" \
    --arg helper "$helper_digest" --arg revision "$source_revision" \
    --arg helper_revision "$helper_source_revision" \
    '{schema:"lunarwing.darkirc-compat/v2",release_id:$release,profile_id:"darkfi-a05956d41-chacha-v1",daemon_sha256:$daemon,helper_sha256:$helper,helper_source_revision:$helper_revision,key_format:"darkfi-chacha-base58-32",source_revision:$revision}' \
    >"$tmp" || die "failed to create DarkIRC compatibility attestation"
  chmod 0444 "$tmp"
  chown root:root "$tmp"
  sudo -u "$test_user" env -i HOME="$(getent passwd "$test_user" | cut -d: -f6)" PATH="/usr/bin:/bin" \
    "$release_dir/lunarwing-darkirc-key-helper" self-test-generator \
    --generator-profile darkfi-a05956d41-chacha-v1 \
    --binary-sha256 "$daemon_digest" --binary-path "$release_dir/darkirc" \
    --helper-sha256 "$helper_digest" --release-id "$release_id" \
    --key-format darkfi-chacha-base58-32 --source-revision "$source_revision" >/dev/null \
    || die "staged DarkIRC generator failed compatibility self-test"
}

darkirc_fsync_path() {
  sync -f -- "$1" || die "could not durably sync DarkIRC release path: $1"
}

darkirc_sync_release_durability() {
  local release_dir="$1"
  darkirc_fsync_path "$release_dir/darkirc" || return 1
  darkirc_fsync_path "$release_dir/lunarwing-darkirc-key-helper" || return 1
  darkirc_fsync_path "$release_dir/attestation.json" || return 1
  darkirc_fsync_path "$release_dir" || return 1
  darkirc_fsync_path "$DARKIRC_RELEASES_DIR" || return 1
  darkirc_fsync_path "$DARKIRC_RELEASE_ROOT" || return 1
  darkirc_fsync_path "$(dirname "$DARKIRC_RELEASE_ROOT")" || return 1
}

reject_legacy_darkirc_path_overrides() {
  local variable
  for variable in LUNARWING_MT_DARKIRC_BIN LUNARWING_MT_DARKIRC_COMPAT_FILE \
                  LUNARWING_MT_DARKIRC_KEY_HELPER; do
    [[ -z "${!variable:-}" ]] \
      || die "$variable is unsupported with atomic DarkIRC releases; use LUNARWING_MT_DARKIRC_RELEASE_ROOT"
  done
}

darkirc_validate_release_id() {
  [[ "$1" =~ ^[a-f0-9]{40}-[a-f0-9]{16}-[a-f0-9]{16}-[a-f0-9]{16}$ ]]
}

darkirc_validate_release_directory() {
  local release_dir="$1" expected_id="${2:-}" mode owner links
  [[ "$release_dir" == "$DARKIRC_RELEASES_DIR/"* ]] || return 1
  local release_id="${release_dir##*/}"
  darkirc_validate_release_id "$release_id" || return 1
  [[ -z "$expected_id" || "$release_id" == "$expected_id" ]] || return 1
  darkirc_validate_root_owned_directory "$release_dir" || return 1
  mode="$(stat -c '%a' "$release_dir" 2>/dev/null || true)"
  owner="$(stat -c '%u' "$release_dir" 2>/dev/null || true)"
  links="$(stat -c '%h' "$release_dir" 2>/dev/null || true)"
  [[ "$mode" == 555 && "$owner" == 0 ]] || return 1
  # Directory st_nlink is filesystem-dependent: 2 on ext4/tmpfs (leaf dirs),
  # 1 on btrfs and overlayfs. The exact-contents check below carries integrity.
  [[ "$links" == 1 || "$links" == 2 ]] || return 1
  darkirc_validate_root_executable "$release_dir/darkirc" || return 1
  darkirc_validate_root_executable "$release_dir/lunarwing-darkirc-key-helper" || return 1
  [[ "$(stat -c '%u:%a:%h' "$release_dir/darkirc" 2>/dev/null)" == "0:555:1" ]] || return 1
  [[ "$(stat -c '%u:%a:%h' "$release_dir/lunarwing-darkirc-key-helper" 2>/dev/null)" == "0:555:1" ]] || return 1
  [[ -f "$release_dir/attestation.json" && ! -L "$release_dir/attestation.json" ]] || return 1
  [[ "$(stat -c '%u:%a:%h' "$release_dir/attestation.json" 2>/dev/null)" == "0:444:1" ]] || return 1
  [[ "$(find "$release_dir" -mindepth 1 -maxdepth 1 -printf '%f\n' 2>/dev/null | LC_ALL=C sort | tr '\n' ' ')" \
    == "attestation.json darkirc lunarwing-darkirc-key-helper " ]]
}

darkirc_validate_release_contents() {
  local release_dir="$1" release_id="$2" daemon_digest="$3" helper_digest="$4"
  local helper_source_revision="$5"
  local attestation="$release_dir/attestation.json"
  darkirc_validate_release_directory "$release_dir" "$release_id" || return 1
  [[ "sha256:$(sha256sum "$release_dir/darkirc" | cut -d' ' -f1)" == "$daemon_digest" ]] \
    || return 1
  [[ "sha256:$(sha256sum "$release_dir/lunarwing-darkirc-key-helper" | cut -d' ' -f1)" == "$helper_digest" ]] \
    || return 1
  jq -e --arg release "$release_id" --arg daemon "$daemon_digest" \
    --arg helper "$helper_digest" --arg revision "$DARKIRC_APPROVED_REV" \
    --arg helper_revision "$helper_source_revision" \
    'type == "object" and
     (keys == ["daemon_sha256","helper_sha256","helper_source_revision","key_format","profile_id","release_id","schema","source_revision"]) and
     .schema == "lunarwing.darkirc-compat/v2" and .release_id == $release and
     .profile_id == "darkfi-a05956d41-chacha-v1" and .daemon_sha256 == $daemon and
     .helper_sha256 == $helper and .helper_source_revision == $helper_revision and
     .key_format == "darkfi-chacha-base58-32" and
     .source_revision == $revision' "$attestation" >/dev/null 2>&1
}

darkirc_resolve_release() {
  local target release_id selector_owner selector_links
  reject_legacy_darkirc_path_overrides
  darkirc_path_components_safe "$DARKIRC_RELEASE_ROOT" || return 1
  darkirc_validate_root_owned_directory "$DARKIRC_RELEASE_ROOT" || return 1
  [[ -L "$DARKIRC_RELEASE_SELECTOR" ]] || return 1
  selector_owner="$(stat -c '%u' "$DARKIRC_RELEASE_SELECTOR" 2>/dev/null || true)"
  selector_links="$(stat -c '%h' "$DARKIRC_RELEASE_SELECTOR" 2>/dev/null || true)"
  [[ "$selector_owner" == 0 && "$selector_links" == 1 ]] || return 1
  target="$(readlink -- "$DARKIRC_RELEASE_SELECTOR")" || return 1
  [[ "$target" == releases/* && "$target" != */*/* ]] || return 1
  release_id="${target#releases/}"
  darkirc_validate_release_id "$release_id" || return 1
  DARKIRC_PINNED_RELEASE="$DARKIRC_RELEASES_DIR/$release_id"
  darkirc_validate_release_directory "$DARKIRC_PINNED_RELEASE" "$release_id"
}

darkirc_publish_selector() {
  local release_id="$1" selector_tmp
  selector_tmp="$DARKIRC_RELEASE_ROOT/.current.$$.tmp"
  rm -f -- "$selector_tmp"
  ln -s -- "releases/$release_id" "$selector_tmp" || return 1
  chown -h root:root "$selector_tmp"
  if ! mv -Tf -- "$selector_tmp" "$DARKIRC_RELEASE_SELECTOR"; then
    rm -f -- "$selector_tmp"
    return 1
  fi
  darkirc_fsync_path "$DARKIRC_RELEASE_ROOT"
}

build_darkirc() {
  local tenant_name="${1:-}" darkirc_src test_user build_tree built_bin source_revision cargo_home
  local staging_root="" staging_dir="" release_dir release_id daemon_digest helper_digest
  darkirc_src="${DARKIRC_SOURCE:-/var/cache/lunarwing/darkfi-source}"
  test_user="${tenant_name:-${SUDO_USER:-nobody}}"
  [[ "$test_user" != root ]] || test_user=nobody
  reject_legacy_darkirc_path_overrides

  say "acquiring build lock for darkirc ..."
  local build_lock_fd build_rc=0
  _lw_lock_open_fd "$BUILD_LOCK" build_lock_fd
  (
    flock -x 200
    [[ "$DARKIRC_REV" == "$DARKIRC_APPROVED_REV" ]] \
      || die "DarkIRC revision is not approved: $DARKIRC_REV"
    if [[ ! -d "$darkirc_src/.git" ]]; then
      local source_parent
      source_parent="$(dirname "$darkirc_src")"
      [[ -d "$source_parent" ]] || install -d -o root -g root -m 0700 "$source_parent"
      darkirc_validate_root_owned_directory "$source_parent" \
        || die "DarkIRC source parent must be root-owned and non-writable"
      say "darkirc source not present at $darkirc_src — cloning pinned source as root ..."
      git clone "$DARKIRC_REPO" "$darkirc_src" || die "darkirc clone failed"
      git -C "$darkirc_src" checkout --detach "$DARKIRC_REV" \
        || die "darkirc checkout '$DARKIRC_REV' failed"
    fi
    darkirc_validate_clean_root_checkout "$darkirc_src" "$DARKIRC_REV" \
      || die "DarkIRC source must be root-owned, clean, and at approved revision"
    [[ -f "$darkirc_src/Makefile" && -f "$darkirc_src/bin/darkirc/Cargo.toml" ]] \
      || die "approved DarkIRC source layout is incomplete"

    ensure_darkirc_build_user
    # The build account must be able to traverse into DARKIRC_BUILD_ROOT and
    # DARKIRC_BUILD_HOME; a restrictive ambient umask can otherwise leave the
    # shared parent non-traversable (e.g. 0700) and fail the unprivileged build.
    install -d -o root -g root -m 0711 "$(dirname "$DARKIRC_BUILD_ROOT")"
    install -d -o root -g root -m 0711 "$DARKIRC_BUILD_ROOT"
    build_tree="$(mktemp -d "$DARKIRC_BUILD_ROOT/build.XXXXXX")"
    cleanup_darkirc_build() {
      [[ -z "$staging_root" ]] || rm -rf -- "$staging_root"
      [[ -z "${build_tree:-}" ]] || rm -rf -- "$build_tree"
      [[ -z "${cargo_home:-}" ]] || rm -rf -- "$cargo_home"
    }
    trap cleanup_darkirc_build EXIT
    git -C "$darkirc_src" archive --format=tar "$DARKIRC_APPROVED_REV" | tar -x -C "$build_tree"
    chown -R "$DARKIRC_BUILD_USER:$DARKIRC_BUILD_GROUP" "$build_tree"
    cargo_home="$(mktemp -d "$DARKIRC_BUILD_HOME/cargo.XXXXXX")"
    install -d -o root -g root -m 0700 "$cargo_home/.cargo"
    chown -R "$DARKIRC_BUILD_USER:$DARKIRC_BUILD_GROUP" "$cargo_home"
    say "building darkirc as $DARKIRC_BUILD_USER from disposable source copy ..."
    # The build tree is a git-archive extraction (no .git), so darkirc's
    # build.rs cannot derive COMMITISH. Provide it from the attested checkout
    # so the embedded version string still carries the approved revision.
    setpriv --reuid="$(id -u "$DARKIRC_BUILD_USER")" \
      --regid="$(id -g "$DARKIRC_BUILD_USER")" --clear-groups --no-new-privs -- \
      env -i HOME="$cargo_home" PATH="/usr/bin:/bin" CARGO_HOME="$cargo_home/.cargo" \
      COMMITISH="$(git -C "$darkirc_src" rev-parse --short HEAD)" \
      MAKEFLAGS=-j8 taskset -c 0-7 make -C "$build_tree" darkirc \
      || die "darkirc build failed"
    darkirc_validate_clean_root_checkout "$darkirc_src" "$DARKIRC_REV" \
      || die "DarkIRC build changed trusted source checkout"
    built_bin="$build_tree/darkirc"
    darkirc_validate_build_artifact "$built_bin" \
      || die "darkirc build artifact failed ownership validation"
    source_revision="$(git -C "$darkirc_src" rev-parse HEAD 2>/dev/null)" \
      || die "could not attest DarkIRC source revision"
    [[ "$source_revision" == "$DARKIRC_APPROVED_REV" ]] \
      || die "DarkIRC checkout is at unapproved revision $source_revision"

    install_darkirc_key_helper
    daemon_digest="sha256:$(sha256sum "$built_bin" | cut -d' ' -f1)"
    helper_digest="sha256:$(sha256sum "$DARKIRC_HELPER_ARTIFACT" | cut -d' ' -f1)"
    release_id="${source_revision}-${DARKIRC_HELPER_SOURCE_REVISION:0:16}-${daemon_digest:7:16}-${helper_digest:7:16}"
    local release_parent
    release_parent="$(dirname "$DARKIRC_RELEASE_ROOT")"
    install -d -o root -g root -m 0755 "$release_parent"
    darkirc_fsync_path "$release_parent"
    darkirc_fsync_path "$(dirname "$release_parent")"
    install -d -o root -g root -m 0755 "$DARKIRC_RELEASE_ROOT" "$DARKIRC_RELEASES_DIR"
    staging_root="$(mktemp -d "$DARKIRC_RELEASES_DIR/.staging.XXXXXX")"
    chown root:root "$staging_root"
    chmod 0755 "$staging_root"
    staging_dir="$staging_root/$release_id"
    install -d -o root -g root -m 0755 "$staging_dir"
    install -o root -g root -m 0555 "$built_bin" "$staging_dir/darkirc"
    install -o root -g root -m 0555 "$DARKIRC_HELPER_ARTIFACT" "$staging_dir/lunarwing-darkirc-key-helper"
    write_darkirc_compatibility "$staging_dir" "$release_id" "$source_revision" "$test_user" \
      "$daemon_digest" "$helper_digest" "$DARKIRC_HELPER_SOURCE_REVISION"
    darkirc_fsync_path "$staging_dir/darkirc"
    darkirc_fsync_path "$staging_dir/lunarwing-darkirc-key-helper"
    darkirc_fsync_path "$staging_dir/attestation.json"
    chmod 0555 "$staging_dir"
    darkirc_fsync_path "$staging_dir"
    release_dir="$DARKIRC_RELEASES_DIR/$release_id"
    if [[ -e "$release_dir" || -L "$release_dir" ]]; then
      darkirc_validate_release_contents "$release_dir" "$release_id" \
        "$daemon_digest" "$helper_digest" "$DARKIRC_HELPER_SOURCE_REVISION" \
        || die "existing immutable DarkIRC release conflicts with build: $release_id"
      rm -rf -- "$staging_root"
      staging_root=""; staging_dir=""
    else
      mv -- "$staging_dir" "$release_dir"
      staging_dir=""
      rmdir -- "$staging_root"
      staging_root=""
      darkirc_fsync_path "$DARKIRC_RELEASES_DIR"
    fi
    darkirc_validate_release_contents "$release_dir" "$release_id" \
      "$daemon_digest" "$helper_digest" "$DARKIRC_HELPER_SOURCE_REVISION" \
      || die "published DarkIRC release failed validation"
    darkirc_sync_release_durability "$release_dir" \
      || die "published DarkIRC release could not be made durable"
    darkirc_publish_selector "$release_id"
    darkirc_resolve_release || die "published DarkIRC selector failed validation"
    rm -rf -- "$build_tree" "$cargo_home"
    build_tree=""; cargo_home=""
    say "darkirc build complete: $release_dir"
    sudo -u "$test_user" "$DARKIRC_RELEASE_DAEMON" --version \
      || say "(darkirc --version not supported, skipping)"
  ) 200>&"$build_lock_fd" || build_rc=$?
  eval "exec $build_lock_fd>&-"
  return "$build_rc"
}

ensure_darkirc_release() {
  local name="$1"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"
  if ! tenant_darkirc_enabled "$name"; then
    say "DarkIRC is disabled for $name; no shared release required"
    return 0
  fi
  if (
    darkirc_load_compatibility >/dev/null 2>&1 \
      && darkirc_release_matches_current_helper_source
  ); then
    say "atomic DarkIRC release already ready for $name"
    return 0
  fi
  say "atomic DarkIRC release missing or invalid; rebuilding before unit activation"
  build_darkirc "$name"
  darkirc_load_compatibility >/dev/null \
    || die "DarkIRC release remained invalid after rebuild"
}

shared_worker_source_root() {  # <names> <with-opencode> <with-kimi> <with-opencode2> <with-pebble> <with-lunardepth>
  local names="$1" with_opencode="$2" with_kimi="$3" with_opencode2="${4:-false}" with_pebble="${5:-false}" with_lunardepth="${6:-false}"
  local name root commit dirty expected_commit="" selected_root=""
  local -a worker_paths=()
  [[ "$with_opencode" != "true" ]] || worker_paths+=(opencode4lunarwing)
  [[ "$with_opencode2" != "true" ]] || worker_paths+=(opencode2.4lunarwing)
  [[ "$with_kimi" != "true" ]] || worker_paths+=(kimicode4lunarwing)
  [[ "$with_pebble" != "true" ]] || worker_paths+=(pebble4lunarwing)
  [[ "$with_lunardepth" != "true" ]] || worker_paths+=(lunardepth4lunarwing)
  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    root="$(tenant_lw_root "$name")"
    commit="$(sudo -u "$name" git -C "$root" rev-parse HEAD 2>/dev/null)" \
      || die "cannot resolve tenant checkout for worker build: $name"
    dirty="$(sudo -u "$name" git -C "$root" status --porcelain --untracked-files=all -- "${worker_paths[@]}")" \
      || die "cannot inspect tenant worker source: $name"
    [[ -z "$dirty" ]] \
      || die "build-all refuses dirty worker source in tenant checkout: $name"
    if [[ -z "$expected_commit" ]]; then
      expected_commit="$commit"
      selected_root="$root"
    elif [[ "$commit" != "$expected_commit" ]]; then
      die "build-all cannot publish one shared worker image from mixed tenant revisions"
    fi
  done <<<"$names"
  [[ -n "$selected_root" ]] || die "no tenant checkout available for worker build"
  printf '%s\n' "$selected_root"
}

build_all() {
  local with_wasm="${1:-false}"
  local with_pebble="${2:-false}"
  local with_opencode="${3:-false}"
  local with_kimi="${4:-false}"
  local with_toolchains="${5:-false}"
  local with_opencode2="${6:-false}"
  local with_lunardepth="${7:-false}"
  local names
  names="$(all_tenant_names)"

  if [[ -z "$names" ]]; then
    say "no tenants registered"
    return 0
  fi

  local worker_source_root=""
  if [[ "$with_opencode" == "true" || "$with_kimi" == "true" || "$with_opencode2" == "true" || "$with_pebble" == "true" || "$with_lunardepth" == "true" ]]; then
    worker_source_root="$(shared_worker_source_root "$names" "$with_opencode" "$with_kimi" "$with_opencode2" "$with_pebble" "$with_lunardepth")"
  fi

  if [[ "$with_pebble" == "true" ]]; then
    say ""
    say "=== Building pebble worker image ==="
    build_pebble_worker "false" "$with_toolchains" "$worker_source_root"
  fi

  if [[ "$with_opencode" == "true" ]]; then
    say ""
    say "=== Building opencode worker image ==="
    build_opencode_worker "false" "$with_toolchains" "$worker_source_root"
  fi

  if [[ "$with_kimi" == "true" ]]; then
    say ""
    say "=== Building kimi worker image ==="
    build_kimi_worker "false" "$with_toolchains" "" "$worker_source_root"
  fi

  if [[ "$with_opencode2" == "true" ]]; then
    say ""
    say "=== Building opencode2 worker image ==="
    build_opencode2_worker "false" "$with_toolchains" "$worker_source_root"
  fi

  if [[ "$with_lunardepth" == "true" ]]; then
    say ""
    say "=== Building and verifying LunarDepth worker image ==="
    build_lunardepth_worker "false" "$with_toolchains" "$worker_source_root"
  fi

  while IFS= read -r name; do
    say ""
    say "=== Building tenant: $name ==="
    build_tenant "$name" "$with_wasm" "false" "false" "false" "$with_toolchains" "false"
  done <<< "$names"
}

# Run git against a worker build's source root as its owner. Check ownership
# before invoking git so a permissive caller safe.directory cannot make git read
# a tenant-owned repository's configuration as root (WI#540).
# Usage: _worker_source_git <source-root> <git args...>
_worker_source_git() {
  local root="$1"; shift
  local owner caller
  owner="$(stat -c %U "$root" 2>/dev/null)" || return 1
  [[ -n "$owner" ]] || return 1
  caller="$(id -un)" || return 1
  if [[ "$owner" != "$caller" ]]; then
    # `cd /`: sudo keeps the caller's cwd, which the owner may not be able to
    # enter (see _ctr).
    ( cd / && exec sudo -u "$owner" git -c safe.directory="$root" -C "$root" "$@" 2>/dev/null )
  else
    # Ignore caller safe.directory entries if discovery walks above this root.
    git -c safe.directory= -C "$root" "$@" 2>/dev/null
  fi
}

# Source revision for a worker image's org.opencontainers.image.revision label.
# Every worker Dockerfile declares ARG SOURCE_REVISION=unknown and CI's
# build-worker-image.sh passes $CI_COMMIT_SHA, but mt-admin builds passed
# nothing, so an image built here could not be traced to a commit afterwards
# (nobody could say which target the promoted kimi 2.2.0 image came from).
# Uncommitted or untracked changes under the worker directory append -dirty so
# the label never claims a commit the image does not match; "unknown" when the
# root is not a readable git checkout.
# Usage: _worker_source_revision <source-root> <worker-subdir>
_worker_source_revision() {
  local root="$1" subdir="$2" revision dirty
  revision="$(_worker_source_git "$root" rev-parse --verify HEAD)" || revision=""
  if ! [[ "$revision" =~ ^[0-9a-f]{40}$ ]]; then
    printf 'unknown'
    return 0
  fi
  # An unreadable status also marks the build dirty: unverified is not clean.
  dirty="$(_worker_source_git "$root" status --porcelain --untracked-files=all -- "$subdir")" || dirty="unverified"
  [[ -z "$dirty" ]] || revision="${revision}-dirty"
  printf '%s' "$revision"
}

WORKER_BUILD_SOURCE_ROOT=""
WORKER_BUILD_SOURCE_REVISION=""
WORKER_BUILD_ARCHIVE_ROOT=""
WORKER_BUILD_PRIOR_EXIT_TRAP=""
WORKER_BUILD_PRIOR_EXIT_ACTION=""

OPERATOR_UPGRADE_TARGET_REF=""
OPERATOR_UPGRADE_TARGET_COMMIT=""
OPERATOR_UPGRADE_TARGET_ERROR=""

_operator_upgrade_git() {
  git -c safe.directory="$LUNARWING_ROOT" -C "$LUNARWING_ROOT" "$@"
}

_operator_worker_release_ref() {  # <branch, tag, remote ref, or commit>
  local requested="$1" candidate probe_output
  local probe_rc=0
  if [[ "$requested" =~ ^[0-9a-f]{40}$ ]]; then
    printf '%s\n' "$requested"
    return 0
  fi
  local -a candidates=()
  case "$requested" in
    refs/*)   candidates=("$requested") ;;
    origin/*) candidates=("refs/remotes/$requested" "refs/heads/${requested#origin/}" "refs/tags/${requested#origin/}") ;;
    *)        candidates=("refs/remotes/origin/$requested" "refs/heads/$requested" "refs/tags/$requested") ;;
  esac
  for candidate in "${candidates[@]}"; do
    git check-ref-format "$candidate" >/dev/null 2>&1 || continue
    probe_rc=0
    probe_output="$(_operator_upgrade_git rev-parse --verify --quiet "${candidate}^{commit}" 2>&1)" \
      || probe_rc=$?
    if [[ "$probe_rc" -eq 0 ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
    if [[ "$probe_rc" -ne 1 || -n "$probe_output" ]]; then
      [[ -z "$probe_output" ]] || printf '%s\n' "$probe_output" >&2
      return "$probe_rc"
    fi
  done
  return 1
}

_resolve_operator_upgrade_target() {  # <branch, tag, remote ref, or commit>
  local requested="$1" release_ref commit
  local resolve_rc=0
  OPERATOR_UPGRADE_TARGET_REF=""
  OPERATOR_UPGRADE_TARGET_COMMIT=""
  OPERATOR_UPGRADE_TARGET_ERROR=""
  release_ref="$(_operator_worker_release_ref "$requested" 2>&1)" || resolve_rc=$?
  if [[ "$resolve_rc" -ne 0 ]]; then
    if [[ "$resolve_rc" -eq 1 && -z "$release_ref" ]]; then
      OPERATOR_UPGRADE_TARGET_ERROR="target ref '$requested' not found in operator checkout $LUNARWING_ROOT"
    else
      OPERATOR_UPGRADE_TARGET_ERROR="cannot inspect target ref '$requested' in operator checkout $LUNARWING_ROOT"
      [[ -z "$release_ref" ]] || OPERATOR_UPGRADE_TARGET_ERROR+=": $release_ref"
    fi
    return "$resolve_rc"
  fi
  commit="$(_operator_upgrade_git rev-parse --verify --quiet "${release_ref}^{commit}" 2>&1)" \
    || resolve_rc=$?
  if [[ "$resolve_rc" -ne 0 ]]; then
    if [[ "$resolve_rc" -eq 1 && -z "$commit" ]]; then
      OPERATOR_UPGRADE_TARGET_ERROR="target ref '$requested' not found in operator checkout $LUNARWING_ROOT"
    else
      OPERATOR_UPGRADE_TARGET_ERROR="cannot resolve target ref '$requested' ($release_ref) in operator checkout $LUNARWING_ROOT"
      [[ -z "$commit" ]] || OPERATOR_UPGRADE_TARGET_ERROR+=": $commit"
    fi
    return "$resolve_rc"
  fi
  OPERATOR_UPGRADE_TARGET_REF="$release_ref"
  OPERATOR_UPGRADE_TARGET_COMMIT="$commit"
}

_default_operator_worker_release_ref() {
  local release_ref
  release_ref="$(git -C "$LUNARWING_ROOT" symbolic-ref --quiet HEAD 2>/dev/null)" || release_ref=""
  if [[ -z "$release_ref" ]]; then
    release_ref="$(git -C "$LUNARWING_ROOT" rev-parse --verify HEAD 2>/dev/null)" || release_ref=""
  fi
  [[ "$release_ref" =~ ^refs/heads/.+$ || "$release_ref" =~ ^[0-9a-f]{40}$ ]] || return 1
  printf '%s\n' "$release_ref"
}

_worker_source_provenance() {  # <tenant source root> <lane> [release ref] [selected commit]
  local source_root="$1" lane="$2" requested="${3:-}" selected_commit="${4:-}"
  local revision dirty owner release_ref
  revision="$(_worker_source_git "$source_root" rev-parse --verify HEAD)" || revision=""
  [[ "$revision" =~ ^[0-9a-f]{40}$ ]] \
    || die "cannot verify tenant worker checkout HEAD: $source_root"
  dirty="$(_worker_source_git "$source_root" status --porcelain --untracked-files=all -- "$lane")" \
    || die "cannot inspect tenant worker source: $source_root"
  [[ -z "$dirty" ]] \
    || die "refusing to build a shared worker image from a dirty tenant checkout: $source_root ($lane)"
  owner="$(stat -c %U "$source_root" 2>/dev/null)" || owner="unknown"
  git -C "$LUNARWING_ROOT" cat-file -e "${revision}^{commit}" 2>/dev/null \
    || die "tenant '$owner' HEAD $revision is unknown to operator checkout $LUNARWING_ROOT"
  if [[ -z "$requested" ]]; then
    requested="$(_default_operator_worker_release_ref)" \
      || die "cannot determine operator release ref for tenant '$owner' HEAD $revision"
  fi
  release_ref="$(_operator_worker_release_ref "$requested")" || release_ref=""
  [[ -n "$release_ref" ]] \
    || die "tenant '$owner' HEAD $revision has no operator release ref matching '$requested'"
  if [[ -n "$selected_commit" ]]; then
    [[ "$selected_commit" =~ ^[0-9a-f]{40}$ ]] \
      || die "selected operator revision is not a full commit: $selected_commit"
    [[ "$revision" == "$selected_commit" ]] \
      || die "tenant '$owner' HEAD $revision does not match selected operator revision $selected_commit"
  fi
  git -C "$LUNARWING_ROOT" merge-base --is-ancestor "$revision" "$release_ref" \
    || die "tenant '$owner' HEAD $revision is not on operator release ref $release_ref"
  WORKER_BUILD_SOURCE_REVISION="$revision"
}

_archive_worker_source() {  # <tenant source root> <lane> [Dockerfile name]
  local source_root="$1" lane="$2" dockerfile_name="${3:-Dockerfile}"
  local tmp_parent tmp archive links optional_path
  local -a paths=("$lane")
  if [[ "$lane" == opencode2.4lunarwing ]]; then
    # WI#1140 (ZP-4): the out-of-band verifier first exists at v2.1.7.0 while
    # the lane directory exists from v2.1.2.0, so naming it unconditionally
    # made git archive die for every tenant revision in v2.1.2.0-v2.1.6.0. Every
    # path below the lane is therefore probed at the tenant revision and only
    # named when that revision has it; an absent one is skipped, never fatal.
    for optional_path in \
        .gitlab/scripts/verify-opencode2-exposure-out-of-band.py \
        .gitlab/scripts/worker_candidate_config.py; do
      if git -C "$LUNARWING_ROOT" cat-file -e "$WORKER_BUILD_SOURCE_REVISION:$optional_path" 2>/dev/null; then
        paths+=("$optional_path")
      fi
    done
  fi
  require_cmd tar
  tmp_parent="${LUNARWING_WORKER_BUILD_TMPDIR:-/var/tmp}"
  [[ -d "$tmp_parent" && ! -L "$tmp_parent" ]] \
    || die "worker archive parent is not a real directory: $tmp_parent"
  tmp="$(mktemp -d "$tmp_parent/lw-worker-source.XXXXXX")" \
    || die "cannot create private worker source archive under $tmp_parent"
  chmod 0700 "$tmp" || { rm -rf -- "$tmp"; die "cannot protect worker source archive $tmp"; }
  archive="$tmp/source.tar"
  if ! git -C "$LUNARWING_ROOT" archive --format=tar --output="$archive" \
      "$WORKER_BUILD_SOURCE_REVISION" -- "${paths[@]}" \
    || ! tar -x -f "$archive" -C "$tmp"; then
    rm -rf -- "$tmp"
    # WI#1140: this used to name only the operator checkout, which sent triage
    # after the wrong cause. Every path here is probed at the tenant revision,
    # so what remains is the lane directory itself or a revision the operator
    # checkout cannot read — say both.
    die "cannot archive tenant revision $WORKER_BUILD_SOURCE_REVISION from operator checkout $LUNARWING_ROOT: the revision may lack $lane, or the operator checkout may not contain it (run 'git -C $LUNARWING_ROOT fetch' and retry)"
  fi
  rm -f -- "$archive" || { rm -rf -- "$tmp"; die "cannot remove worker source archive stream"; }
  links="$(find "$tmp" ! -type f ! -type d -print -quit)" \
    || { rm -rf -- "$tmp"; die "cannot validate worker source archive $tmp"; }
  [[ -z "$links" ]] || { rm -rf -- "$tmp"; die "worker source archive contains a link or special file"; }
  links="$(find "$tmp" -type f -links +1 -print -quit)" \
    || { rm -rf -- "$tmp"; die "cannot validate worker source archive links"; }
  [[ -z "$links" ]] || { rm -rf -- "$tmp"; die "worker source archive contains a hard link"; }
  [[ -f "$tmp/$lane/$dockerfile_name" && ! -L "$tmp/$lane/$dockerfile_name" ]] \
    || { rm -rf -- "$tmp"; die "archived worker source has no regular $lane/$dockerfile_name"; }
  WORKER_BUILD_SOURCE_ROOT="$tmp"
  WORKER_BUILD_ARCHIVE_ROOT="$tmp"
}

_prepare_worker_build_source() {  # <source root> <lane> [release ref] [Dockerfile name] [selected commit]
  local source_root="$1" lane="$2" release_ref="${3:-}" dockerfile_name="${4:-Dockerfile}" selected_commit="${5:-}"
  WORKER_BUILD_SOURCE_ROOT="$source_root"
  WORKER_BUILD_ARCHIVE_ROOT=""
  if [[ "$source_root" == "$LUNARWING_ROOT" ]]; then
    WORKER_BUILD_SOURCE_REVISION="$(_worker_source_revision "$source_root" "$lane")"
    return 0
  fi
  _worker_source_provenance "$source_root" "$lane" "$release_ref" "$selected_commit"
  _archive_worker_source "$source_root" "$lane" "$dockerfile_name"
}

_cleanup_worker_build_context() {  # <archive root>
  local root="$1"
  [[ -n "$root" && -d "$root" && ! -L "$root" ]] || return 0
  rm -rf -- "$root"
}

_worker_build_context_begin() {
  WORKER_BUILD_PRIOR_EXIT_TRAP=""
  WORKER_BUILD_PRIOR_EXIT_ACTION=""
  # Bash reports the parent's EXIT trap inside a subshell; never re-arm it there.
  if [[ "$BASHPID" == "$$" ]]; then
    WORKER_BUILD_PRIOR_EXIT_TRAP="$(trap -p EXIT)"
    if [[ -n "$WORKER_BUILD_PRIOR_EXIT_TRAP" ]]; then
      local -a trap_parts=()
      eval "trap_parts=($WORKER_BUILD_PRIOR_EXIT_TRAP)"
      WORKER_BUILD_PRIOR_EXIT_ACTION="${trap_parts[2]:-}"
    fi
  fi
  trap '_worker_build_context_exit $?' EXIT
}

_worker_build_context_exit() {  # <status>
  local status="$1"
  trap - EXIT
  _cleanup_worker_build_context "$WORKER_BUILD_ARCHIVE_ROOT" || true
  if [[ "$BASHPID" == "$$" && -n "$WORKER_BUILD_PRIOR_EXIT_ACTION" ]]; then
    eval "$WORKER_BUILD_PRIOR_EXIT_ACTION"
  fi
  exit "$status"
}

_worker_build_context_finish() {
  [[ -n "$WORKER_BUILD_ARCHIVE_ROOT" ]] || return 0
  _cleanup_worker_build_context "$WORKER_BUILD_ARCHIVE_ROOT" \
    || die "cannot remove worker source archive $WORKER_BUILD_ARCHIVE_ROOT"
  WORKER_BUILD_ARCHIVE_ROOT=""
  if [[ "$BASHPID" == "$$" && -n "$WORKER_BUILD_PRIOR_EXIT_TRAP" ]]; then
    eval "$WORKER_BUILD_PRIOR_EXIT_TRAP"
  else
    trap - EXIT
  fi
  WORKER_BUILD_PRIOR_EXIT_TRAP=""
  WORKER_BUILD_PRIOR_EXIT_ACTION=""
}

# WI#527: the image tag a worker build writes. Defaults to :latest so every
# existing caller (build-tenant, build-all, per-lane verbs) is unchanged; the
# upgrade path sets LUNARWING_WORKER_IMAGE_TAG to a candidate tag so the images
# build while the tenant still runs and are promoted only after every selected
# lane has succeeded (run-287 SX-2).
worker_image_tag() {
  printf '%s' "${LUNARWING_WORKER_IMAGE_TAG:-latest}"
}

worker_image_ref() {  # <lane> [tag]
  printf 'lunarwing-worker-%s:%s' "$1" "${2:-$(worker_image_tag)}"
}

# WI#1097: which lanes receive the forwarded SSH agent socket? This is the
# SINGLE source of truth for the matrix. The mount site in
# mt-admin-lib/09-worker-config.sh calls this helper, and the build-time gate
# worker_ssh_client_smoke runs only for lanes it returns true for. Default is
# no socket, so an unlisted new lane fails safe rather than inheriting a
# credential it cannot use. Keep kimi and lunardepth out (WI#206 / LunarDepth).
worker_ssh_agent_lanes() {
  printf '%s\n' opencode opencode2 pebble
}

worker_receives_ssh_agent() {  # <lane>
  local lane
  while IFS= read -r lane; do
    [[ "$1" != "$lane" ]] || return 0
  done < <(worker_ssh_agent_lanes)
  return 1
}

# WI#1138: the operator revision that introduced each lane's ssh client, i.e.
# the commit that made the lane's image satisfy the WI#1089/WI#1097 gate. The
# build gate itself lives in the operator checkout while the image is built from
# the TARGET ref, so an operator checkout newer than the target applies a gate
# that ref cannot satisfy (measured: upgrade to v2.2.3.1, whose pebble image
# predates the client, died at the first lane after minutes of building).
#
# Only lanes whose Dockerfile gained the client AFTER the first release need an
# entry; a lane that has shipped it since its first commit has no floor and is
# never preflighted. Keep this map in step with worker_ssh_agent_lanes: the
# preflight reads it per lane, and an unlisted lane simply has no floor.
#
# The full sha is deliberate: the preflight compares it with
# `git merge-base --is-ancestor` against the resolved target commit, so a short
# sha or a ref name would silently stop matching.
declare -A WORKER_SSH_CLIENT_GATE_COMMITS=(
  [pebble]=46c7935919bbdcb297032f36b564c0d60db48de7   # item-1089: install ssh client in pebble worker
)

# Does <revision> already ship the ssh client <lane>'s gate requires?
#   0 — yes: the gate-introducing commit is an ancestor of <revision> (or is it)
#   1 — no: both are known to the operator checkout and it is not an ancestor
#   2 — unknown: either side is missing from the operator checkout
# Ancestry is the signal because the gate commit is the one that added the
# client to that lane's Dockerfile; a later commit that removes it again still
# fails the build-time smoke, which this preflight never replaces.
_worker_revision_ships_ssh_client() {  # <lane> <revision>
  local lane="$1" revision="$2" gate_commit
  gate_commit="${WORKER_SSH_CLIENT_GATE_COMMITS[$lane]:-}"
  [[ -n "$gate_commit" ]] || return 0
  [[ "$revision" =~ ^[0-9a-f]{40}$ ]] || return 2
  _operator_upgrade_git cat-file -e "${gate_commit}^{commit}" 2>/dev/null || return 2
  _operator_upgrade_git cat-file -e "${revision}^{commit}" 2>/dev/null || return 2
  _operator_upgrade_git merge-base --is-ancestor "$gate_commit" "$revision" 2>/dev/null
}

# The revision a candidate build's images will be built from: the operator
# resolved <selected_commit> for an upgrade, otherwise the tenant checkout HEAD
# the lane builders archive from. Prints nothing when neither is readable.
#
# A selected commit that is NOT a full sha is an unknown answer, not a cue to
# fall back: an upgrade passes one it already resolved, and quietly reading the
# tenant HEAD instead would judge a revision the build never uses.
_worker_ssh_gate_revision() {  # <tenant> <selected commit>
  local name="$1" selected_commit="$2" source_root revision
  if [[ -n "$selected_commit" ]]; then
    [[ "$selected_commit" =~ ^[0-9a-f]{40}$ ]] || return 1
    printf '%s' "$selected_commit"
    return 0
  fi
  source_root="$(tenant_lw_root "$name" 2>/dev/null)" || return 1
  [[ -n "$source_root" ]] || return 1
  revision="$(_worker_source_git "$source_root" rev-parse --verify HEAD 2>/dev/null)" || return 1
  [[ "$revision" =~ ^[0-9a-f]{40}$ ]] || return 1
  printf '%s' "$revision"
}

# WI#1138: refuse an upgrade target whose worker images cannot satisfy the
# operator checkout's ssh gate, BEFORE any lane is built, so the operator sees
# the dead zone in seconds instead of after a full candidate build.
#
# This only ever refuses early: it never disables, skips or relaxes
# worker_ssh_client_smoke, so a target that does ship the client is still
# probed on the built image exactly as before. An unknown revision or an
# operator checkout that does not carry the gate commit cannot be preflighted,
# so the build-time gate remains the only judge for those.
worker_ssh_gate_preflight() {  # <tenant> <selected commit> <lane>...
  local name="$1" selected_commit="$2" lane revision gate_commit status unknown=() missing=()
  shift 2
  [[ "$#" -gt 0 ]] || return 0
  revision="$(_worker_ssh_gate_revision "$name" "$selected_commit")" || revision=""
  for lane in "$@"; do
    worker_receives_ssh_agent "$lane" || continue
    [[ -n "${WORKER_SSH_CLIENT_GATE_COMMITS[$lane]:-}" ]] || continue
    if [[ -z "$revision" ]]; then status=2; else
      _worker_revision_ships_ssh_client "$lane" "$revision" && status=0 || status=$?
    fi
    case "$status" in
      0) ;;
      1) missing+=("$lane") ;;
      *) unknown+=("$lane") ;;
    esac
  done
  [[ "${#missing[@]}" -eq 0 ]] || _worker_ssh_gate_refuse "$name" "$revision" "${missing[@]}"
  [[ "${#unknown[@]}" -eq 0 ]] && return 0
  say "WARNING: cannot preflight the WI#1089 ssh gate for lane(s) ${unknown[*]} (target revision or gate commit not readable in $LUNARWING_ROOT); the build-time gate still applies" >&2
  return 0
}

# One refusal message for every lane that cannot satisfy the gate, naming the
# gate, the ref that introduced it, and the tenant-safe state left behind.
_worker_ssh_gate_refuse() {  # <tenant> <revision> <lane>...
  local name="$1" revision="$2" lane gate_commit details=""
  shift 2
  for lane in "$@"; do
    gate_commit="${WORKER_SSH_CLIENT_GATE_COMMITS[$lane]:-}"
    details+="${details:+, }$lane (gate commit ${gate_commit:-unknown})"
  done
  die "refusing to build worker candidate image(s) that cannot satisfy the operator checkout's WI#1089 ssh gate: $details. Target revision ${revision:-unknown} predates that commit, so its image ships no ssh client and the gate can never pass. Upgrade to a release that contains the gate commit, or run the lane builder directly from a checkout at the target. Tenant '$name' was not stopped and no worker image was built."
}

# WI#1097: the one SSH capability gate for every lane that receives the agent
# socket. Previously the `command -v ssh` probe lived only in build_pebble_worker
# (WI#1089), so a different lane could mount the socket while shipping no client,
# and git-over-SSH failed at fork with 'cannot run ssh'. This probes the freshly
# built image (capability, not a Dockerfile string match); lanes outside the
# matrix skip it.
#
# CONTAINER_RT is set explicitly so the probe hits the same store the build
# wrote to. LUNARWING_PEBBLE_TOOLCHAIN_SMOKE remains a harness stub hook: the
# existing hooking convention is a stub executable on disk, not a function, so
# this runs as an external command. As in the WI#1089 fix, the default resolves
# from THIS library's location (never the tenant LUNARWING_ROOT).
worker_ssh_client_smoke() {  # <lane> <image-ref>
  local worker="$1" image_ref="$2" smoke_lib_dir smoke_script
  worker_receives_ssh_agent "$worker" || return 0
  smoke_lib_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
  [[ -n "$smoke_lib_dir" ]] || die "$worker worker smoke script could not be located from ${BASH_SOURCE[0]} (WI#1097)"
  smoke_script="${LUNARWING_PEBBLE_TOOLCHAIN_SMOKE:-$smoke_lib_dir/../../../pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh}"
  say "smoke-checking task-container ssh client for $worker (WI#1097) ..."
  CONTAINER_RT="$CONTAINER_RT" "$smoke_script" ssh "$image_ref" \
    || die "$worker worker ssh smoke check failed (WI#1097: this lane receives SSH_AUTH_SOCK, so its image must ship an ssh client)"
}

# WI#1346: the operator's probe may be newer than the selected image. Read
# the download from the prepared build context (the operator's private Git
# archive for tenant builds). Require exactly one reviewed pin before building.
_pebble_go_version() {  # <prepared Dockerfile>
  local version
  version="$(sed -nE 's@^[[:space:]]*-fsSLo /tmp/go\.tgz "https://go\.dev/dl/go([0-9.]+)\.linux-\$\{ARCH\}\.tar\.gz";.*@\1@p' "$1")" || return 1
  case "$version" in
    1.27.5|1.24.3) printf '%s\n' "$version" ;;
    *) return 1 ;;
  esac
}

build_pebble_worker() {
  local no_cache="${1:-false}"
  local with_toolchains="${2:-false}"
  local source_root="${3:-$LUNARWING_ROOT}"
  local release_ref="${4:-}" selected_commit="${5:-}"
  _prepare_worker_build_source "$source_root" pebble4lunarwing "$release_ref" Dockerfile "$selected_commit"
  source_root="$WORKER_BUILD_SOURCE_ROOT"
  local pebble_dir="${source_root}/pebble4lunarwing"
  local source_revision="$WORKER_BUILD_SOURCE_REVISION"
  [[ -z "$WORKER_BUILD_ARCHIVE_ROOT" ]] || _worker_build_context_begin

  [[ -d "$pebble_dir" ]] || die "pebble worker dir not found at $pebble_dir"

  ensure_container_runtime

  local toolchain_desc="slim (no toolchains)" go_version=""
  if [[ "$with_toolchains" == "true" ]]; then
    go_version="$(_pebble_go_version "$pebble_dir/Dockerfile")" \
      || die "pebble worker $source_revision: expected exactly one reviewed Go archive pin in pebble4lunarwing/Dockerfile; refusing toolchain build"
    toolchain_desc="fat (Rust, Go $go_version, C++)"
  fi
  local -a revision_args=(--build-arg "SOURCE_REVISION=$source_revision")
  say "building pebble worker Docker image [$toolchain_desc] (source revision: $source_revision) ..."
  local cache_flag=""
  [[ "$no_cache" == "true" ]] && cache_flag="--no-cache"

  local -a toolchain_args=()
  [[ "$with_toolchains" == "true" ]] && toolchain_args=(--build-arg WITH_TOOLCHAINS=true)

  # Fat builds target a candidate tag first: the toolchain smoke gate below
  # must pass before the image is re-tagged to the build's output tag, so a
  # failed probe can never replace the previous good image (WI#334).
  # WI#527: the output tag honours LUNARWING_WORKER_IMAGE_TAG (upgrade builds
  # write a candidate tag and promote after every lane succeeded).
  local output_tag build_tag
  output_tag="$(worker_image_ref pebble)"
  build_tag="${output_tag}-candidate-$$"

  if [[ "$CONTAINER_RT" == "podman" ]]; then
    # --network=host: podman's default build network
    # can't reach the internet for RUN steps on this host; the host netns has IPv4.
    # --format docker (O4): preserve the Dockerfile HEALTHCHECK (podman OCI drops it).
    podman build $cache_flag "${toolchain_args[@]}" "${revision_args[@]}" --network=host --format docker -t "$build_tag" -f "$pebble_dir/Dockerfile" "$source_root" \
      || die "pebble worker image build failed"
  else
    docker build $cache_flag "${toolchain_args[@]}" "${revision_args[@]}" -t "$build_tag" -f "$pebble_dir/Dockerfile" "$source_root" \
      || die "pebble worker image build failed"
  fi

  # CONTAINER_RT is passed explicitly: the smoke must probe the same store
  # this build just wrote to (its own autodetect prefers podman, which may
  # not be the build runtime).
  # LUNARWING_PEBBLE_TOOLCHAIN_SMOKE is a test hook for harnesses to stub
  # the probe; it is undocumented on purpose and only settable from the
  # build operator's own environment.
  #
  # The default resolves from THIS library file's own location, not from
  # LUNARWING_ROOT. Callers legitimately point LUNARWING_ROOT at a tenant
  # source root, which carries no pebble4lunarwing/scripts, and the smoke is
  # an operator-side tool: resolving through LUNARWING_ROOT made the gate
  # fail with "No such file or directory" on a slim build whose source root
  # was a tenant checkout (WI#1089). BASH_SOURCE is derived from the file
  # itself, so the environment cannot redirect it the way it can
  # LUNARWING_ROOT - which is what makes "the operator checkout, never the
  # tenant source root" true by construction rather than by assumption.
  local smoke_lib_dir
  smoke_lib_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
  [[ -n "$smoke_lib_dir" ]] || die "pebble worker smoke script could not be located from ${BASH_SOURCE[0]} (WI#1089)"
  local smoke_script="${LUNARWING_PEBBLE_TOOLCHAIN_SMOKE:-$smoke_lib_dir/../../../pebble4lunarwing/scripts/smoke-task-shell-toolchain.sh}"
  # WI#1089: the task container is given SSH_AUTH_SOCK, so every profile must
  # ship an ssh client to use it. This is an SSH-only gate for slim images and
  # runs before the fat toolchain gate.
  say "smoke-checking task-container ssh client (WI#1089) ..."
  CONTAINER_RT="$CONTAINER_RT" "$smoke_script" ssh "$build_tag" \
    || die "pebble worker ssh smoke check failed (WI#1089)"
  if [[ "$with_toolchains" == "true" ]]; then
    # WI#334: prove the task-shell toolchain anchors on the freshly built fat
    # image (pebble's real /bin/sh -lc spawn mode plus a sanitised shell).
    # The slim image has no toolchains, so the toolchain probe is fat-only.
    say "smoke-checking task-shell toolchain anchors (WI#334) ..."
    CONTAINER_RT="$CONTAINER_RT" "$smoke_script" image "$build_tag" "$go_version" \
      || die "pebble worker task-shell toolchain smoke check failed (WI#334; expected Go $go_version for $source_revision)"
  fi
  "$CONTAINER_RT" tag "$build_tag" "$output_tag" || die "pebble worker image tag failed"
  "$CONTAINER_RT" rmi "$build_tag" >/dev/null 2>&1 || true

  say "pebble worker image built: $output_tag [$toolchain_desc] (revision $source_revision)"
  _worker_build_context_finish
}

build_opencode_worker() {
  local no_cache="${1:-false}"
  local with_toolchains="${2:-false}"
  local source_root="${3:-$LUNARWING_ROOT}"
  local release_ref="${4:-}" selected_commit="${5:-}"
  _prepare_worker_build_source "$source_root" opencode4lunarwing "$release_ref" Dockerfile "$selected_commit"
  source_root="$WORKER_BUILD_SOURCE_ROOT"
  local opencode_dir="${source_root}/opencode4lunarwing"
  local source_revision="$WORKER_BUILD_SOURCE_REVISION"
  [[ -z "$WORKER_BUILD_ARCHIVE_ROOT" ]] || _worker_build_context_begin

  [[ -d "$opencode_dir" ]] || die "opencode worker dir not found at $opencode_dir"

  ensure_container_runtime

  local toolchain_desc="slim (no toolchains)"
  [[ "$with_toolchains" == "true" ]] && toolchain_desc="fat (with Rust/Go/C++ toolchains)"
  local -a revision_args=(--build-arg "SOURCE_REVISION=$source_revision")
  say "building opencode worker Docker image [$toolchain_desc] (source revision: $source_revision) ..."

  local -a cache_args=()
  [[ "$no_cache" == "true" ]] && cache_args=(--no-cache)

  local -a toolchain_args=()
  [[ "$with_toolchains" == "true" ]] && toolchain_args=(--build-arg WITH_TOOLCHAINS=true)

  local output_tag candidate_tag
  output_tag="$(worker_image_ref opencode)"
  candidate_tag="${output_tag}-ssh-check-$$"

  if [[ "$CONTAINER_RT" == "podman" ]]; then
    local -a layer_args=()
    if [[ "$no_cache" == "true" ]]; then
      # --no-cache avoids reading old layers but still creates new intermediate
      # layers by default. Drop safe dangling images first, then keep this large
      # Bun build in one layer per stage to reduce peak storage and inode use.
      say "pruning dangling Podman images before uncached OpenCode build ..."
      if ! podman image prune -f >/dev/null; then
        say "WARNING: failed to prune dangling Podman images; continuing build" >&2
      fi
      layer_args=(--layers=false)
    fi
    podman build "${cache_args[@]}" "${layer_args[@]}" "${toolchain_args[@]}" "${revision_args[@]}" --network=host --format docker -t "$candidate_tag" "$opencode_dir" \
      || die "opencode worker image build failed"
  else
    docker build "${cache_args[@]}" "${toolchain_args[@]}" "${revision_args[@]}" -t "$candidate_tag" "$opencode_dir" \
      || die "opencode worker image build failed"
  fi

  worker_ssh_client_smoke opencode "$candidate_tag"
  "$CONTAINER_RT" tag "$candidate_tag" "$output_tag" || die "opencode worker image tag failed"
  "$CONTAINER_RT" rmi "$candidate_tag" >/dev/null 2>&1 || true
  say "opencode worker image built: $output_tag [$toolchain_desc] (revision $source_revision)"
  _worker_build_context_finish
}

_opencode2_snapshot_source() {
  local source_root="$1" source="$2"
  local parent base resolved_parent prefix
  parent="$(dirname -- "$source")"
  base="$(basename -- "$source")"
  resolved_parent="$(realpath -e -- "$parent")" || {
    echo "ERROR: cannot resolve checkout source parent for $source (WI#425 out-of-band)" >&2
    return 1
  }
  prefix="${source_root%/}/"
  if [[ "$resolved_parent" != "$source_root" && "$resolved_parent" != "$prefix"* ]]; then
    echo "ERROR: checkout source $source escapes the checkout root (WI#425 out-of-band)" >&2
    return 1
  fi
  printf '%s/%s\n' "$resolved_parent" "$base"
}

# Resolve every source parent below the canonical checkout, copy without
# following final links, then refuse every link or special file before any
# snapshot Python is executed. The snapshot is root-owned and read-only.
_opencode2_snapshot_checkout() {
  local source_root="$1" opencode2_dir="$2" tmp_dir="$3"
  local snapshot="$tmp_dir/checkout" name source resolved_root
  local lane="$snapshot/opencode2.4lunarwing"
  resolved_root="$(realpath -e -- "$source_root")" || return 1
  mkdir -p "$snapshot/.gitlab/scripts" "$lane" || return 1
  for name in scripts config; do
    source="$(_opencode2_snapshot_source "$resolved_root" "$opencode2_dir/$name")" || return 1
    cp -R --no-dereference --no-preserve=ownership -- \
      "$source" "$lane/$name" || return 1
  done
  for name in entrypoint.sh entrypoint-split.sh health_server.py agent_comm_protocol.json; do
    source="$(_opencode2_snapshot_source "$resolved_root" "$opencode2_dir/$name")" || return 1
    cp -R --no-dereference --no-preserve=ownership -- \
      "$source" "$lane/$name" || return 1
  done
  for name in verify-opencode2-exposure-out-of-band.py worker_candidate_config.py; do
    # worker_candidate_config.py exists only from the revision that split it out
    # of the verifier (ZP-4). An older tenant revision has a self-contained
    # verifier; a newer one that lacks the module fails at its import.
    if [[ "$name" == worker_candidate_config.py \
        && ! -e "$source_root/.gitlab/scripts/$name" && ! -L "$source_root/.gitlab/scripts/$name" ]]; then
      continue
    fi
    source="$(_opencode2_snapshot_source "$resolved_root" \
      "$source_root/.gitlab/scripts/$name")" || return 1
    cp -R --no-dereference --no-preserve=ownership -- \
      "$source" "$snapshot/.gitlab/scripts/$name" || return 1
  done
  if [[ -n "$(find "$snapshot" ! -type f ! -type d -print -quit)" ]]; then
    echo "ERROR: checkout snapshot contains a link or special file (WI#425 out-of-band)" >&2
    return 1
  fi
  chmod -R go-w,a+rX "$snapshot" || return 1
  printf '%s\n' "$snapshot"
}

# Verify by immutable image ID using the same tar policy as protected CI.
# Tenant-controlled Python runs only as nobody, with an empty environment.
# Usage: _verify_opencode2_image_out_of_band <image-id> <source-root> <wrapper-sha256>
_verify_opencode2_image_out_of_band() (
  local image_ref="$1" source_root="$2" wrapper_anchor="$3"
  local opencode2_dir="$source_root/opencode2.4lunarwing"
  local cid='' tmp_dir inputs archive config_json config_file snapshot snapshot_anchor
  local python nobody_uid nobody_gid work
  [[ -n "$image_ref" && -d "$opencode2_dir" && "$wrapper_anchor" =~ ^[0-9a-f]{64}$ ]] || return 2

  tmp_dir="$(mktemp -d "/var/tmp/lw-oob.XXXXXX")" || return 1
  trap '_status=$?; [[ -z "$cid" ]] || "$CONTAINER_RT" rm -f "$cid" >/dev/null 2>&1 || true; rm -rf "$tmp_dir"; exit "$_status"' EXIT
  inputs="$tmp_dir/inputs"
  mkdir -m 0700 "$inputs" || return 1
  cid="$("$CONTAINER_RT" create --pull=never "$image_ref" 2>/dev/null)" || cid=''
  if [[ -z "$cid" || ! "$cid" =~ ^[[:alnum:]]+$ ]]; then
    echo "ERROR: out-of-band verification could not create a container from $image_ref" >&2
    return 1
  fi
  archive="$inputs/rootfs.tar"
  if ! "$CONTAINER_RT" export --output "$archive" "$cid" >/dev/null 2>&1 \
     || [[ ! -f "$archive" || -L "$archive" ]]; then
    echo "ERROR: cannot export the opencode2 image filesystem (WI#425 out-of-band)" >&2
    return 1
  fi
  config_json="$("$CONTAINER_RT" image inspect "$image_ref" 2>/dev/null)" || {
    echo "ERROR: cannot inspect full image config for $image_ref (WI#425 out-of-band)" >&2
    return 1
  }
  config_file="$inputs/image-config.json"
  printf '%s' "$config_json" > "$config_file" || return 1
  snapshot="$(_opencode2_snapshot_checkout "$source_root" "$opencode2_dir" "$tmp_dir")" || return 1
  snapshot_anchor="$(sha256sum < "$snapshot/opencode2.4lunarwing/scripts/opencode-exposure-guard.sh")" || return 1
  snapshot_anchor="${snapshot_anchor%% *}"
  if [[ "$snapshot_anchor" != "$wrapper_anchor" ]]; then
    echo "ERROR: checkout wrapper changed between build and verification (WI#425 out-of-band)" >&2
    return 1
  fi

  python="$(command -v python3)" || return 1
  nobody_uid="$(id -u nobody 2>/dev/null)" || nobody_uid=''
  nobody_gid="$(id -g nobody 2>/dev/null)" || nobody_gid=''
  if [[ ! "$nobody_uid" =~ ^[1-9][0-9]*$ || ! "$nobody_gid" =~ ^[1-9][0-9]*$ ]]; then
    echo "ERROR: an unprivileged nobody account is required for out-of-band verification" >&2
    return 1
  fi
  work="$tmp_dir/work"
  mkdir -m 0700 "$work" \
    && chown "$nobody_uid:$nobody_gid" "$work" "$inputs" "$archive" "$config_file" \
    && chmod 0711 "$tmp_dir" && chmod 0700 "$work" "$inputs" \
    && chmod 0600 "$archive" "$config_file" || return 1
  if ! setpriv --reuid="$nobody_uid" --regid="$nobody_gid" --clear-groups --no-new-privs -- \
      env -i PATH=/usr/bin:/bin PYTHONDONTWRITEBYTECODE=1 \
      "$python" -I "$snapshot/.gitlab/scripts/verify-opencode2-exposure-out-of-band.py" \
      --archive "$archive" --config "$config_file" --workspace-dir "$work"; then
    echo "ERROR: shared opencode2 export verification failed (WI#425 out-of-band)" >&2
    return 1
  fi
  say "out-of-band verify: $image_ref passes the shared tar/config exposure policy"
)

# Builder capability floor for the opencode2 image's inline `RUN --network=none`
# smoke step. Kept separate from build_opencode2_worker so upgrade-tenant can
# preflight it BEFORE stopping the tenant (WI#456): build_tenant rebuilds
# pebble/opencode/kimi first and only then reaches this gate, so on a host below
# the floor the build's failure lands after the tenant is already stopped.
#
# Never dies: a caller decides how to fail. Returns 0 when the active builder
# meets the floor, otherwise 1 with an operator-actionable reason in
# OPENCODE2_BUILDER_FLOOR_PROBLEM. It runs outside command substitution so
# ensure_container_runtime's CONTAINER_RT/MT_ROOTLESS detection reaches the
# caller's shell.
OPENCODE2_BUILDER_FLOOR_PROBLEM=""
opencode2_builder_supported() {
  OPENCODE2_BUILDER_FLOOR_PROBLEM=""
  ensure_container_runtime
  if [[ "$CONTAINER_RT" == "podman" ]]; then
    if ! podman_supports_run_network; then
      OPENCODE2_BUILDER_FLOOR_PROBLEM="opencode2 worker builds require Podman >= 4.5 (Buildah >= 1.30) for RUN --network=none; upgrade Podman before rebuilding"
      return 1
    fi
    return 0
  fi
  case "${DOCKER_BUILDKIT:-1}" in
    1|true|True|TRUE|t|T) ;;
    *)
      OPENCODE2_BUILDER_FLOOR_PROBLEM="opencode2 worker builds require Docker BuildKit for RUN --network=none; enable DOCKER_BUILDKIT=1 (legacy builder unsupported)"
      return 1
      ;;
  esac
  if ! docker buildx version >/dev/null 2>&1; then
    OPENCODE2_BUILDER_FLOOR_PROBLEM="opencode2 worker builds require Docker BuildKit with the buildx plugin; install buildx before rebuilding"
    return 1
  fi
  return 0
}

build_opencode2_worker() {
  local no_cache="${1:-false}"
  local with_toolchains="${2:-false}"
  local source_root="${3:-$LUNARWING_ROOT}"
  local release_ref="${4:-}" selected_commit="${5:-}"
  _prepare_worker_build_source "$source_root" opencode2.4lunarwing "$release_ref" Dockerfile "$selected_commit"
  source_root="$WORKER_BUILD_SOURCE_ROOT"
  local opencode2_dir="${source_root}/opencode2.4lunarwing"
  local source_revision="$WORKER_BUILD_SOURCE_REVISION"
  [[ -z "$WORKER_BUILD_ARCHIVE_ROOT" ]] || _worker_build_context_begin

  [[ -d "$opencode2_dir" ]] || die "opencode2 worker dir not found at $opencode2_dir"

  opencode2_builder_supported \
    || die "$OPENCODE2_BUILDER_FLOOR_PROBLEM"

  local toolchain_desc="slim (no toolchains)"
  [[ "$with_toolchains" == "true" ]] && toolchain_desc="fat (with Rust/Go/C++ toolchains)"
  local -a revision_args=(--build-arg "SOURCE_REVISION=$source_revision")
  say "building opencode2 worker Docker image [$toolchain_desc] (source revision: $source_revision) ..."

  local -a cache_args=()
  [[ "$no_cache" == "true" ]] && cache_args=(--no-cache)

  local -a toolchain_args=()
  [[ "$with_toolchains" == "true" ]] && toolchain_args=(--build-arg WITH_TOOLCHAINS=true)

  # WI#357 run-106 GJ-3(a): pass the checkout's exposure-guard wrapper digest
  # for the in-image --image-filesystem comparison. This detects accidental
  # drift; an adversarial Dockerfile can still replace the environment or
  # checker — the WI#425 out-of-band verification below re-checks the built
  # image host-side with the checkout's own bytes.
  local wrapper_file="$opencode2_dir/scripts/opencode-exposure-guard.sh" wrapper_anchor
  wrapper_anchor=$(sha256sum < "$wrapper_file") || die "cannot hash $wrapper_file"
  wrapper_anchor=${wrapper_anchor%% *}
  [[ "$wrapper_anchor" =~ ^[0-9a-f]{64}$ ]] || die "invalid wrapper sha256 for $wrapper_file"

  # A per-build tag and --iidfile avoid cross-build verification races. Verify
  # and promote only the immutable ID; the friendly tag is never trusted.
  # WI#527: the verified ID is tagged at the build's output tag (candidate on the
  # upgrade path, :latest otherwise) so a pre-stop build never disturbs the
  # running lane's image until every selected lane succeeded.
  local candidate_tag="lunarwing-worker-opencode2:candidate-$$" iid_file image_id output_tag
  output_tag="$(worker_image_ref opencode2)"
  iid_file="$(mktemp "${TMPDIR:-/tmp}/lw-opencode2-iid.XXXXXX")" \
    || die "cannot create opencode2 image-id file"
  local -a identity_args=(--iidfile "$iid_file")
  if [[ "$CONTAINER_RT" == "podman" ]]; then
    local -a layer_args=()
    if [[ "$no_cache" == "true" ]]; then
      say "pruning dangling Podman images before uncached OpenCode 2 build ..."
      if ! podman image prune -f >/dev/null; then
        say "WARNING: failed to prune dangling Podman images; continuing build" >&2
      fi
      layer_args=(--layers=false)
    fi
    # --network=host: on affected tenant hosts, the default Podman build
    # network cannot reach upstreams while the host netns can. Consequence (WI#511):
    # every RUN step in the worker images shares the HOST socket table, so a
    # build-time listener check must scope itself — the opencode2 runtime smoke
    # does that with `RUN --network=none` (its own private netns, loopback up)
    # rather than trying to attribute host listeners to a uid.
    podman build "${cache_args[@]}" "${layer_args[@]}" "${toolchain_args[@]}" "${revision_args[@]}" --build-arg "LUNARWING_WRAPPER_SHA256=$wrapper_anchor" --network=host --format docker "${identity_args[@]}" -t "$candidate_tag" "$opencode2_dir" \
      || { rm -f "$iid_file"; die "opencode2 worker image build failed"; }
  else
    # Explicit opt-in prevents Docker silently falling back to the legacy builder.
    DOCKER_BUILDKIT=1 docker build "${cache_args[@]}" "${toolchain_args[@]}" "${revision_args[@]}" --build-arg "LUNARWING_WRAPPER_SHA256=$wrapper_anchor" "${identity_args[@]}" -t "$candidate_tag" "$opencode2_dir" \
      || { rm -f "$iid_file"; die "opencode2 worker image build failed"; }
  fi
  image_id="$(<"$iid_file")"
  rm -f "$iid_file"
  [[ "$image_id" =~ ^(sha256:)?[0-9a-f]{64}$ ]] \
    || die "opencode2 build did not produce a valid immutable image ID"

  # WI#1140: the out-of-band verifier only exists from v2.1.7.0, so a tenant
  # revision in v2.1.2.0-v2.1.6.0 archives no verifier and has nothing to run
  # here. Without this gate the snapshot copy below would fail and the build
  # would die claiming the image failed verification, misattributing a missing
  # script to the image it never got to check.
  if [[ -f "$source_root/.gitlab/scripts/verify-opencode2-exposure-out-of-band.py" \
      && ! -L "$source_root/.gitlab/scripts/verify-opencode2-exposure-out-of-band.py" ]]; then
    if ! _verify_opencode2_image_out_of_band "$image_id" "$source_root" "$wrapper_anchor"; then
      "$CONTAINER_RT" rmi "$candidate_tag" >/dev/null 2>&1 || true
      die "out-of-band opencode2 image verification FAILED for $image_id (WI#425)"
    fi
  else
    say "WARNING: revision $source_revision has no out-of-band exposure verifier; skipping the WI#425 check and promoting an unverified image. Upgrade the tenant to v2.1.7.0 or newer, then rebuild." >&2
  fi
  worker_ssh_client_smoke opencode2 "$image_id"
  "$CONTAINER_RT" tag "$image_id" "$output_tag" \
    || die "cannot re-tag verified $image_id as $output_tag"
  "$CONTAINER_RT" rmi "$candidate_tag" >/dev/null 2>&1 || true

  say "opencode2 worker image built: $output_tag [$toolchain_desc] (revision $source_revision)"
  _worker_build_context_finish
}

build_kimi_worker() {
  local no_cache="${1:-false}"
  local with_toolchains="${2:-false}"
  local kimi_code_version="${3:-}"
  local source_root="${4:-$LUNARWING_ROOT}"
  local release_ref="${5:-}" selected_commit="${6:-}"
  _prepare_worker_build_source "$source_root" kimicode4lunarwing "$release_ref" Dockerfile "$selected_commit"
  source_root="$WORKER_BUILD_SOURCE_ROOT"
  local kimi_dir="${source_root}/kimicode4lunarwing"
  local source_revision="$WORKER_BUILD_SOURCE_REVISION"
  [[ -z "$WORKER_BUILD_ARCHIVE_ROOT" ]] || _worker_build_context_begin

  [[ -d "$kimi_dir" ]] || die "kimi worker dir not found at $kimi_dir"

  ensure_container_runtime

  local toolchain_desc="slim (no toolchains)"
  [[ "$with_toolchains" == "true" ]] && toolchain_desc="fat (with Rust/Go/C++ toolchains)"
  local version_desc="Dockerfile default"
  [[ -z "$kimi_code_version" ]] || version_desc="$kimi_code_version"
  local -a revision_args=(--build-arg "SOURCE_REVISION=$source_revision")
  say "building kimi worker Docker image [$toolchain_desc] (kimi-code version: ${version_desc}, source revision: $source_revision) ..."

  local -a cache_args=()
  [[ "$no_cache" == "true" ]] && cache_args=(--no-cache)

  local -a toolchain_args=()
  [[ "$with_toolchains" == "true" ]] && toolchain_args=(--build-arg WITH_TOOLCHAINS=true)

  local -a version_args=()
  [[ -z "$kimi_code_version" ]] || version_args=(--build-arg KIMI_CODE_VERSION="${kimi_code_version}")
  # WI#1097: build to a candidate tag and promote only after the ssh gate, so a
  # future "kimi receives the socket" matrix edit probes the fresh image
  # instead of an $output_tag that already replaced the last-good one. Today
  # kimi is outside the matrix, so worker_ssh_client_smoke is a no-op and the
  # promote is a plain retag.
  local output_tag candidate_tag
  output_tag="$(worker_image_ref kimi)"
  candidate_tag="${output_tag}-ssh-check-$$"

  if [[ "$CONTAINER_RT" == "podman" ]]; then
    local -a layer_args=()
    if [[ "$no_cache" == "true" ]]; then
      say "pruning dangling Podman images before uncached Kimi build ..."
      if ! podman image prune -f >/dev/null; then
        say "WARNING: failed to prune dangling Podman images; continuing build" >&2
      fi
      layer_args=(--layers=false)
    fi
    podman build "${cache_args[@]}" "${layer_args[@]}" "${toolchain_args[@]}" "${version_args[@]}" "${revision_args[@]}" --network=host --format docker -t "$candidate_tag" "$kimi_dir" \
      || die "kimi worker image build failed"
  else
    docker build "${cache_args[@]}" "${toolchain_args[@]}" "${version_args[@]}" "${revision_args[@]}" -t "$candidate_tag" "$kimi_dir" \
      || die "kimi worker image build failed"
  fi

  worker_ssh_client_smoke kimi "$candidate_tag"
  "$CONTAINER_RT" tag "$candidate_tag" "$output_tag" || die "kimi worker image tag failed"
  "$CONTAINER_RT" rmi "$candidate_tag" >/dev/null 2>&1 || true
  say "kimi worker image built: $output_tag [$toolchain_desc] (revision $source_revision)"
  _worker_build_context_finish
}

# ── WASM install ─────────────────────────────────────────────────────────────

channel_crate_name() {
  case "$1" in
    weechat) printf 'weechat_relay_channel' ;;
    *)       printf '%s_channel' "$1" ;;
  esac
}

tool_binary_name() {
  printf '%s_tool' "$(printf '%s' "$1" | tr '-' '_')"
}

wasm_registry_crate_name() {  # <repo> <tools-src|channels-src> <source-basename>
  local repo="$1" source_root="$2" source_basename="$3"
  local source_dir="$source_root/${source_basename%/}"
  local registry_crate="" crate_name="" matches=0
  while IFS= read -r registry_crate; do
    crate_name="${registry_crate//-/_}"
    matches=$((matches + 1))
  done < <(jq -r --arg source_dir "$source_dir" '
    select(.source.dir == $source_dir
      and (.source.crate_name | type == "string")
      and (.source.crate_name | length > 0))
    | .source.crate_name' "$repo"/registry/"${source_root%-src}"/*.json 2>/dev/null)
  [[ "$matches" -eq 1 ]] || return 1
  printf '%s' "$crate_name"
}

install_wasm_tenant() {
  local name="$1" build_result="${2:-}"
  name="$(sanitize_name "$name")"
  tenant_exists_in_registry "$name" || die "tenant '$name' not found in registry"

  local repo state_dir
  repo="$(tenant_repo "$name")"
  state_dir="$(tenant_state_dir "$name")"

  local channels_dir="$state_dir/channels"
  local tools_dir="$state_dir/tools"

  mkdir -p "$channels_dir" "$tools_dir"

  # Resolve wasm-tools. add-tenant installs it for the *tenant* user under
  # ~/.cargo/bin; this function runs as root/admin, so prefer the tenant's copy
  # (otherwise we'd miss it and warn spuriously) before falling back to the
  # admin PATH. Output is chowned to the tenant at the end either way.
  local wasm_tools="" tenant_wasm_tools
  tenant_wasm_tools="$(tenant_home "$name")/.cargo/bin/wasm-tools"
  if [[ -x "$tenant_wasm_tools" ]]; then
    wasm_tools="$tenant_wasm_tools"
  elif command -v wasm-tools >/dev/null 2>&1; then
    wasm_tools="wasm-tools"
  fi

  local has_wasm_tools=true
  if [[ -z "$wasm_tools" ]]; then
    say "note: wasm-tools not installed — installing raw WASM components (works fine; skipping optional debug-info strip)"
    has_wasm_tools=false
  fi

  local installed=0 skipped=0
  local -a built_keys=()
  local -A built_outputs=()
  if [[ "$build_result" == built ]]; then
    local output
    while IFS= read -r output; do
      built_outputs["$output"]=1
    done < <(jq -r 'select(.source.dir and .source.crate_name) |
      .source.dir + "/target/wasm32-wasip2/release/" + (.source.crate_name | gsub("-"; "_")) + ".wasm"' \
      "$repo"/registry/{tools,channels}/*.json)
  fi

  say "installing WASM channels to $channels_dir..."
  for dir in "$repo/channels-src"/*/; do
    [[ -d "$dir" ]] || continue
    local ch_name crate_name src_wasm dest_wasm caps_src caps_dest
    ch_name="$(basename "$dir")"
    crate_name="$(wasm_registry_crate_name "$repo" channels-src "$ch_name" \
      || channel_crate_name "$ch_name")"
    src_wasm="${dir%/}/target/wasm32-wasip2/release/${crate_name}.wasm"
    dest_wasm="$channels_dir/${ch_name}.wasm"
    caps_src="$dir/${ch_name}.capabilities.json"
    caps_dest="$channels_dir/${ch_name}.capabilities.json"

    if [[ ! -f "$src_wasm" ]]; then
      skipped=$((skipped + 1))
      # WI#1085: a source artifact that was not rebuilt must not silently
      # leave the previous install in place with no diagnostic. Its build-time
      # version is the artifact's identity, not the daemon's.
      if [[ -f "$dest_wasm" ]]; then
        say "WARNING: channel $ch_name keeps the installed artifact (built by release $(extension_artifact_recorded_release "$state_dir" "$ch_name")); no freshly built source artifact was found" >&2
        say "         refresh: $0 build-tenant $name --with-wasm --require-wasm, then $0 install-wasm $name" >&2
      fi
      continue
    fi

    # Honor the enable_darkirc tenant flag: without --enable-darkirc the
    # tenant has no darkirc adapter, and installing the channel anyway starts
    # a 3s poll loop against a nonexistent default adapter (log-flooding
    # connect errors). Skip installing it and drop stale artifacts.
    if [[ "$ch_name" == "darkirc" ]] && ! tenant_darkirc_enabled "$name"; then
      rm -f "$dest_wasm" "$caps_dest"
      skipped=$((skipped + 1))
      say "  skipping channel: darkirc (tenant darkirc disabled)"
      continue
    fi

    if [[ "$has_wasm_tools" == "true" ]]; then
      "$wasm_tools" component new "$src_wasm" -o "$dest_wasm" 2>/dev/null \
        || cp "$src_wasm" "$dest_wasm"
      "$wasm_tools" strip "$dest_wasm" -o "$dest_wasm" 2>/dev/null || true
    else
      cp "$src_wasm" "$dest_wasm"
    fi

    if [[ -f "$caps_src" ]]; then
      cp "$caps_src" "$caps_dest"
    fi
    say "  installed channel: $ch_name"
    installed=$((installed + 1))
    if [[ -n "${built_outputs[${src_wasm#"$repo/"}]:-}" ]]; then
      built_keys+=("channels/$ch_name")
    fi
  done

  say "installing WASM tools to $tools_dir..."
  for dir in "$repo/tools-src"/*/; do
    [[ -d "$dir" ]] || continue
    local t_name bin_name install_name src_wasm dest_wasm caps_src caps_dest
    t_name="$(basename "$dir")"
    bin_name="$(wasm_registry_crate_name "$repo" tools-src "$t_name" \
      || tool_binary_name "$t_name")"
    install_name="${t_name}-tool"
    src_wasm="${dir%/}/target/wasm32-wasip2/release/${bin_name}.wasm"
    dest_wasm="$tools_dir/${install_name}.wasm"
    caps_dest="$tools_dir/${install_name}.capabilities.json"

    if [[ ! -f "$src_wasm" ]]; then
      skipped=$((skipped + 1))
      if [[ -f "$dest_wasm" ]]; then
        say "WARNING: tool $install_name keeps the installed artifact (built by release $(extension_artifact_recorded_release "$state_dir" "$install_name")); no freshly built source artifact was found" >&2
        say "         refresh: $0 build-tenant $name --with-wasm --require-wasm, then $0 install-wasm $name" >&2
      fi
      continue
    fi

    if [[ "$has_wasm_tools" == "true" ]]; then
      "$wasm_tools" component new "$src_wasm" -o "$dest_wasm" 2>/dev/null \
        || cp "$src_wasm" "$dest_wasm"
      "$wasm_tools" strip "$dest_wasm" -o "$dest_wasm" 2>/dev/null || true
    else
      cp "$src_wasm" "$dest_wasm"
    fi

    caps_src="$dir/${install_name}.capabilities.json"
    if [[ ! -f "$caps_src" ]]; then
      caps_src="$dir/${t_name}.capabilities.json"
    fi
    if [[ -f "$caps_src" ]]; then
      cp "$caps_src" "$caps_dest"
    fi
    say "  installed tool: $install_name"
    installed=$((installed + 1))
    if [[ -n "${built_outputs[${src_wasm#"$repo/"}]:-}" ]]; then
      built_keys+=("tools/$install_name")
    fi
  done

  # The tenant-side artifact record writer requires tenant ownership of the
  # parent and any existing record. Complete the ownership handoff and
  # tenant-specific capability patches before publishing it (WI#1099).
  local tenant_gid
  tenant_gid="$(id -g "$name")" || die "cannot resolve primary group for tenant '$name'"
  chown -hR -- "$name:$tenant_gid" "$channels_dir" "$tools_dir" \
    || die "WASM ownership handoff failed for tenant '$name'; artifact record was not published"
  # WI#1113: ownership is not enough. The owned-parent writers also refuse a
  # parent carrying group/other write bits, and these directories take the
  # tenant account's umask (0775 on a umask-002 host), so normalize the mode
  # after every handoff — this is the path that heals a host whose directories
  # were created before the fix, and the one refresh-extensions re-enters.
  tenant_dir_owned_parent_ok "$name" "$channels_dir" \
    && tenant_dir_owned_parent_ok "$name" "$tools_dir" \
    || die "could not normalize the artifact directory mode for tenant '$name'; artifact record was not published"
  # The tenant-UID writer requires both the channel directory and the copied
  # capabilities file to be tenant-owned before it can replace the file.
  # Source caps contain generic 9001/6681 ports, not this tenant's ports.
  patch_weechat_caps "$name"
  patch_ssh_tool_allowlist "$name"

  local gotify_config="$state_dir/workspace/config/gotify.json"
  if [[ -f "$gotify_config" ]] && [[ -f "$tools_dir/gotify-tool.capabilities.json" ]]; then
    local gotify_url
    gotify_url="$(jq -r '.url // empty' "$gotify_config" 2>/dev/null)"
    if [[ -n "$gotify_url" ]]; then
      configure_gotify_capabilities "$name" "$gotify_url"
    fi
  fi

  # WI#1085: record installed-artifact provenance (artifact version, release
  # and source commit) after all files and capabilities have reached their
  # final tenant-owned state. A later verify can prove the installed artifact
  # is current even when its source did not change between daemon releases.
  # WI#1113: a publish that cannot land is fatal — an install that exits 0
  # with no provenance record reports success for a state that verifies
  # UNVERIFIED on every run, and refresh-extensions re-enters this same path,
  # so a warning here can never be acted on.
  extension_artifacts_write "$state_dir" "$repo" "$name" \
    "${built_keys[@]}" \
    || die "could not write the installed-artifact record for tenant '$name'; refusing to report a successful install with no provenance (run 'lunarwing-mt-admin.sh verify-extensions $name' for the artifact detail)"

  say "WASM install for $name: $installed installed, $skipped skipped (not built)"
}

install_wasm_all() {
  local names
  names="$(all_tenant_names)"

  if [[ -z "$names" ]]; then
    say "no tenants registered"
    return 0
  fi

  # WI#1113: install_wasm_tenant dies when it cannot publish the artifact
  # record, and `die` exits the whole process — a fleet install would abort on
  # the first such tenant and never reach the rest. Run each tenant in a
  # subshell so one failure is contained, and report the fleet status instead
  # of exiting 0 with tenants left uninstalled.
  local failures=() name
  while IFS= read -r name; do
    [[ -n "$name" ]] || continue
    say ""
    say "=== Installing WASM for tenant: $name ==="
    if ! ( install_wasm_tenant "$name" ); then
      failures+=("$name")
    fi
  done <<< "$names"

  if ((${#failures[@]} > 0)); then
    say "WARNING: WASM install failed for: ${failures[*]}" >&2
    return 1
  fi
  return 0
}

# Cargo builds can refresh tracked lockfiles in nested standalone crates. Restore
# them only when they are the sole tracked changes; otherwise preserve everything
# and fail. Untracked tenant runtime directories do not block checkout.
prepare_tenant_checkout() {
  local name="$1" lw_root="$2" target_ref="$3"
  local tgit=(sudo -u "$name" git -c safe.directory="$lw_root" -C "$lw_root")
  local dirty dirty_locks staged_changes other_unstaged checkout_error

  if ! dirty="$("${tgit[@]}" status --short --untracked-files=no)"; then
    die "failed to inspect tracked changes in $lw_root"
  fi
  if [[ -n "$dirty" ]]; then
    if ! dirty_locks="$("${tgit[@]}" diff --name-only -- ':(glob)**/Cargo.lock')" \
      || ! staged_changes="$("${tgit[@]}" diff --cached --name-only)" \
      || ! other_unstaged="$("${tgit[@]}" diff --name-only -- . ':(exclude,glob)**/Cargo.lock')"; then
      die "failed to classify tracked changes in $lw_root"
    fi

    if [[ -n "$dirty_locks" && -z "$staged_changes" && -z "$other_unstaged" ]]; then
      say "restoring build-regenerated Cargo.lock files before checkout:"
      while IFS= read -r lockfile; do
        say "  $lockfile"
      done <<<"$dirty_locks"
      "${tgit[@]}" restore --worktree -- ':(glob)**/Cargo.lock' \
        || die "failed to restore build-regenerated Cargo.lock files"
    fi

    if ! dirty="$("${tgit[@]}" status --short --untracked-files=no)"; then
      die "failed to inspect tracked changes in $lw_root"
    fi
  fi
  if [[ -n "$dirty" ]]; then
    say "tracked changes still present in tenant checkout:"
    while IFS= read -r changed; do
      say "  $changed"
    done <<<"$dirty"
    die "checkout $lw_root has tracked changes; commit or stash them, then re-run (tenant was not stopped)"
  fi

  if ! checkout_error="$("${tgit[@]}" read-tree --dry-run -m -u HEAD "$target_ref" 2>&1)"; then
    say "target checkout preflight failed:"
    while IFS= read -r detail; do
      say "  $detail"
    done <<<"$checkout_error"
    die "checkout $target_ref would not be safe (tenant was not stopped)"
  fi
}

recover_failed_tenant_checkout() {
  local name="$1" lw_root="$2" target="$3" previous_commit="$4"
  local tgit=(sudo -u "$name" git -c safe.directory="$lw_root" -C "$lw_root")
  local current_commit dirty

  if current_commit="$("${tgit[@]}" rev-parse --verify HEAD 2>/dev/null)" \
    && dirty="$("${tgit[@]}" status --short --untracked-files=no 2>/dev/null)" \
    && [[ "$current_commit" == "$previous_commit" && -z "$dirty" ]]; then
    # TD-9: this runs before the stop (WI#527 candidate build), so the tenant
    # is still running — don't try to restart it.
    die "git checkout $target failed; tracked tree is unchanged, tenant '$name' is still running its previous build"
  fi

  die "git checkout $target failed after repository state changed; tenant '$name' is still running — stop it and check the checkout manually: $0 stop-tenant $name"
}
