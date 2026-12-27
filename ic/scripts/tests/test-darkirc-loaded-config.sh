#!/usr/bin/env bash
# Loaded-configuration evidence for Stage B confirmation, exercised against real
# processes rather than stubs.
#
# The adapter's /health carries no loaded-config fingerprint, so the
# configuration leg of the confirmation gate reads the daemon process itself.
# This harness drives that evidence against real /proc entries, because a
# wrong field index or a wrong /proc path would otherwise pass every mocked
# test while the gate never actually proves anything.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lunarwing-mt-admin.sh
source "$SCRIPT_DIR/../lunarwing-mt-admin.sh"

fixture="$(mktemp -d)"
holder_pids=()

cleanup() {
  local pid
  for pid in "${holder_pids[@]:-}"; do
    [[ -n "$pid" ]] || continue
    pkill -P "$pid" 2>/dev/null || true
    kill "$pid" 2>/dev/null || true
  done
  rm -rf "$fixture"
}
trap cleanup EXIT

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

TENANT=alice
state_dir="$fixture/state"
config_path="$state_dir/darkirc/darkirc_config.toml"
mkdir -p "$(dirname "$config_path")"

# Only the identity of the process is stubbed; the /proc reads are real.
STUB_PID=""
tenant_state_dir() { printf '%s\n' "$state_dir"; }
darkirc_daemon_pid() { [[ -n "$STUB_PID" ]] || return 1; printf '%s\n' "$STUB_PID"; }

write_config() {
  printf 'irc_listen = "tcp://127.0.0.1:21001"\n' >"$config_path"
}

# A stand-in daemon whose argv is exactly what the real unit passes, optionally
# holding the configuration open for its lifetime.
#
# The argv must survive into the long-lived process, so the shim is a shell
# script that waits WITHOUT exec-ing: the kernel hands it argv
# [/bin/sh, <shim>, --config, <path>, 30], which is what /proc/<pid>/cmdline
# must show. A descriptor opened before exec is inherited and stays open.
# Only the daemon's identity is stubbed; every /proc read is real.
shim="$fixture/daemon-shim"
printf '#!/bin/sh\nsleep 30\n' >"$shim"
chmod 0755 "$shim"

spawn_holder() {
  local argv_path="$1" hold_fd="$2" cmdline
  python3 - "$shim" "$argv_path" "$hold_fd" <<'PYEOF' &
import os
import sys

shim, path, hold = sys.argv[1], sys.argv[2], sys.argv[3]
if hold == "true":
    fd = os.open(path, os.O_RDONLY)
    os.set_inheritable(fd, True)
os.execv(shim, ["darkirc", "--config", path, "30"])
PYEOF
  STUB_PID=$!
  holder_pids+=("$STUB_PID")
  # Wait for the real exec, not a fixed guess at Python's startup time.
  for _ in {1..100}; do
    cmdline="$(tr '\0' '\n' <"/proc/$STUB_PID/cmdline" 2>/dev/null || true)"
    if grep -Fqx -- "--config" <<<"$cmdline" \
      && grep -Fqx -- "$argv_path" <<<"$cmdline"; then
      return 0
    fi
    sleep 0.02
  done
  fail "daemon shim did not exec"
}

expected_digest() {
  printf 'sha256:%s\n' "$(sha256sum -- "$config_path" | cut -d' ' -f1)"
}

# The ordering gate measures subsecond boot-relative time, so a gap comfortably
# above CLK_TCK's 10ms tick is enough regardless of wall-clock second edges.
write_config
sleep 0.2

# ── Fresh process, correct argv, configuration held open ───────────────────
spawn_holder "$config_path" true
got="$(darkirc_loaded_config_digest "$TENANT")" \
  || fail "a fresh daemon holding the intended config produced no evidence"
[[ "$got" == "$(expected_digest)" ]] \
  || fail "held-descriptor digest $got != $(expected_digest)"

# ── Fresh process, correct argv, configuration already closed ─────────────
# Kumo 36984: a loader that parses and closes the file is normal, and it leaves
# no descriptor. Nothing observable proves which bytes it read, so this must
# now yield NO evidence at all. The previous path fallback certified whatever
# bytes sat at the path, which is exactly the pre-start forge below.
write_config
sleep 0.2
spawn_holder "$config_path" false
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "a daemon that closed the config was certified from path bytes"
fi

# ── Kumo 36984: forged BEFORE the daemon spawns, then parsed and closed ────
# The measured hole. The attacker writes the file in place before the restart,
# so ctime legitimately precedes the process start and the ordering leg is
# satisfied; the daemon spawns against the path and closes it, so the fd leg is
# absent and the gate used to degrade to hashing the path. The forged bytes
# must not be certified as the configuration the daemon loaded.
write_config
sleep 0.2
printf 'irc_listen = "tcp://127.0.0.1:29995"\n' >"$config_path"
sleep 0.2
spawn_holder "$config_path" false
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "bytes forged before the restart were certified as the loaded configuration"
fi

# ── Kumo 36984 negative control: forged before spawn, descriptor held ──────
# The same pre-start forge against a daemon that HOLDS the file open. The fd leg
# still resolves by inode identity, so this must be accepted: it proves the
# refusal above comes from the missing descriptor, not from the forge alone.
write_config
sleep 0.2
printf 'irc_listen = "tcp://127.0.0.1:29994"\n' >"$config_path"
sleep 0.2
spawn_holder "$config_path" true
got="$(darkirc_loaded_config_digest "$TENANT")" \
  || fail "a daemon holding the file open produced no evidence"
[[ "$got" == "$(expected_digest)" ]] \
  || fail "held-descriptor digest $got != $(expected_digest)"

# ── Healthy service, stale configuration ───────────────────────────────────
# The exact case health alone cannot see: the daemon started before the
# configuration was last written, so it cannot have loaded it.
write_config
sleep 0.2
spawn_holder "$config_path" true
printf 'irc_listen = "tcp://127.0.0.1:21002"\n' >"$config_path"
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "a daemon older than the configuration was accepted as having loaded it"
fi

# ── Security-hunter 36931, attack 1: backdated atomic replacement ──────────
# The daemon loaded and still holds the intended bytes. An attacker with a
# write path into the state directory atomically replaces the path with
# attacker-chosen content and BACKDATES the replacement's mtime to before the
# daemon started, so an mtime-based ordering check would pass. The replacement
# must not be certified as the configuration the daemon loaded.
write_config
sleep 0.2
spawn_holder "$config_path" true
attacker_path="$fixture/attacker.toml"
printf 'irc_listen = "tcp://127.0.0.1:29999"\n' >"$attacker_path"
touch -d '2020-01-01 00:00:00' "$attacker_path"
mv -f -- "$attacker_path" "$config_path"
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "a backdated atomic replacement was certified as the loaded configuration"
fi

# ── Security-hunter 36931, attack 2: backdated in-place overwrite ──────────
# Same goal, no rename: the inode survives, so only the ordering leg can catch
# it, and an mtime backdate would hide it. ctime cannot be backdated.
write_config
sleep 0.2
spawn_holder "$config_path" true
printf 'irc_listen = "tcp://127.0.0.1:29998"\n' >"$config_path"
touch -d '2020-01-01 00:00:00' "$config_path"
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "a backdated in-place overwrite was certified as the loaded configuration"
fi

# ── Security-hunter 36931, negative control: replacement, no backdating ────
# The refused path must not depend on the backdate: an honest replacement after
# the daemon started is refused too, because the daemon cannot have loaded it.
write_config
sleep 0.2
spawn_holder "$config_path" true
printf 'irc_listen = "tcp://127.0.0.1:29997"\n' >"$attacker_path"
mv -f -- "$attacker_path" "$config_path"
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "an honest post-start replacement was certified as the loaded configuration"
fi

# ── A daemon that holds a decoy descriptor on a different inode ────────────
# The fd leg must select by inode identity. Here the daemon holds a descriptor
# on an unrelated file whose path string is identical only by name, so a
# path-string match would have hashed the decoy; identity matching must not.
# With the path fallback gone this must yield no evidence at all.
write_config
sleep 0.2
spawn_holder "$config_path" false
decoy="$fixture/decoy.toml"
printf 'irc_listen = "tcp://127.0.0.1:29996"\n' >"$decoy"
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "a daemon with no descriptor on the configuration produced evidence"
fi

# ── Wrong configuration path in argv ───────────────────────────────────────
other_path="$fixture/other.toml"
printf 'irc_listen = "tcp://127.0.0.1:21003"\n' >"$other_path"
write_config
sleep 0.2
spawn_holder "$other_path" true
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "a daemon started against another path was accepted"
fi

# ── No process at all ──────────────────────────────────────────────────────
STUB_PID=""
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "an unresolvable daemon PID produced evidence"
fi

# ── Missing configuration ──────────────────────────────────────────────────
write_config
sleep 0.2
spawn_holder "$config_path" false
rm -f "$config_path"
if darkirc_loaded_config_digest "$TENANT" >/dev/null 2>&1; then
  fail "a missing configuration produced evidence"
fi

# ── The recorded generation is what carries the closed-file case ───────────
# The digest reader alone can no longer prove a parse-and-closed daemon. The
# operator path proves it through the record mt-admin writes around its own
# restart: the daemon's own descriptor, captured before anything else can move
# the file. These cases drive that record directly against the real /proc reads.
RECORD_EXCHANGE=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
darkirc_generation_record_dir() { printf '%s\n' "$fixture/records"; }
mkdir -p "$fixture/records"
chmod 700 "$fixture/records"

# A record path must never be built from an unvalidated exchange ID.
if darkirc_generation_record_path "../../etc/passwd" >/dev/null 2>&1; then
  fail "a traversing exchange ID produced a record path"
fi
if darkirc_generation_record_path "00000000000000000000000000000000" >/dev/null 2>&1; then
  fail "the all-zero exchange ID produced a record path"
fi
darkirc_generation_record_path "$RECORD_EXCHANGE" >/dev/null 2>&1 \
  || fail "a valid exchange ID produced no record path"

# A closed-file daemon records `loaded closed`, which is no evidence.
write_config
sleep 0.2
spawn_holder "$config_path" false
darkirc_generation_record_clear "$RECORD_EXCHANGE" || true
darkirc_generation_record_intended "$RECORD_EXCHANGE" "$config_path" \
  || fail "the intended generation was not recorded"
darkirc_generation_record_after "$RECORD_EXCHANGE" "$config_path" \
  || fail "the post-restart generation was not recorded"
darkirc_generation_record_loaded "$RECORD_EXCHANGE" "$config_path" "$STUB_PID" \
  || fail "the loaded generation was not recorded"
if darkirc_generation_verdict "$TENANT" "$RECORD_EXCHANGE" >/dev/null 2>&1; then
  fail "a parse-and-closed daemon produced a generation verdict"
fi

# A daemon holding the file open records the generation it actually holds, and
# only that produces a match.
write_config
sleep 0.2
spawn_holder "$config_path" true
darkirc_generation_record_clear "$RECORD_EXCHANGE" || true
darkirc_generation_record_intended "$RECORD_EXCHANGE" "$config_path" \
  || fail "the intended generation was not recorded"
darkirc_generation_record_after "$RECORD_EXCHANGE" "$config_path" \
  || fail "the post-restart generation was not recorded"
darkirc_generation_record_loaded "$RECORD_EXCHANGE" "$config_path" "$STUB_PID" \
  || fail "the loaded generation was not recorded"
verdict="$(darkirc_generation_verdict "$TENANT" "$RECORD_EXCHANGE")" \
  || fail "a held descriptor produced no generation verdict"
[[ "${verdict%% *}" == match ]] \
  || fail "expected a match, got: $verdict"
[[ "${verdict##* }" == "$(expected_digest)" ]] \
  || fail "match digest ${verdict##* } != $(expected_digest)"

# A file that moved across the restart window yields no claim at all: the
# before and after observations describe different generations.
write_config
sleep 0.2
spawn_holder "$config_path" true
darkirc_generation_record_clear "$RECORD_EXCHANGE" || true
darkirc_generation_record_intended "$RECORD_EXCHANGE" "$config_path" \
  || fail "the intended generation was not recorded"
printf 'irc_listen = "tcp://127.0.0.1:29993"\n' >"$config_path"
darkirc_generation_record_after "$RECORD_EXCHANGE" "$config_path" \
  || fail "the post-restart generation was not recorded"
darkirc_generation_record_loaded "$RECORD_EXCHANGE" "$config_path" "$STUB_PID" \
  || fail "the loaded generation was not recorded"
if darkirc_generation_verdict "$TENANT" "$RECORD_EXCHANGE" >/dev/null 2>&1; then
  fail "a generation that moved across the restart window produced a verdict"
fi

# A record whose recorded PID is no longer the running daemon describes a
# process that has since been replaced, so it proves nothing.
write_config
sleep 0.2
spawn_holder "$config_path" true
darkirc_generation_record_clear "$RECORD_EXCHANGE" || true
darkirc_generation_record_intended "$RECORD_EXCHANGE" "$config_path" \
  || fail "the intended generation was not recorded"
darkirc_generation_record_after "$RECORD_EXCHANGE" "$config_path" \
  || fail "the post-restart generation was not recorded"
darkirc_generation_record_loaded "$RECORD_EXCHANGE" "$config_path" 999999 \
  || fail "the loaded generation was not recorded"
if darkirc_generation_verdict "$TENANT" "$RECORD_EXCHANGE" >/dev/null 2>&1; then
  fail "a record for a replaced process produced a verdict"
fi

printf 'ALL TESTS PASSED\n'
