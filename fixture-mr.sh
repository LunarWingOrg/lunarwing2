#!/usr/bin/env bash
# WI#882: `worker-failure-log` gives an operator the first-failure evidence for
# one worker lane without a hand-run `podman logs`: the lane's container state
# and a bounded tail of its bridge and task container logs. The item reports
# both configured workers unreachable after an upgrade with a generic
# "Connection refused" as the only evidence; the host-side container logs were
# not reachable from the agent's view at all.
#
# Pins:
#  - the lane allowlist and the line-count argument are validated before any
#    runtime call, so a typo cannot shell out to a made-up container
#  - an absent bridge container is named, not silently skipped
#  - both the bridge and task container logs are read when they exist
#  - credential-shaped values are redacted before a line is printed: a token in
#    a URL query, a bearer header, an API-key assignment, a URL user part
#    (the item asks for evidence "without exposing credentials")
#  - ordinary counters (`prompt_tokens=12`) are left alone
#  - every line then passes through sanitize_display_value (unprintable bytes)
#  - when the redaction filter cannot run, no log line is printed
#  - systemd journals are read independently of live manager state
#  - OpenRC shows only complete bounded tails, including unterminated lines
#  - an unknown tenant is refused
#
# WI#1294: `worker-failure-log` is the evidence collector run precisely when a
# lane is failing, so an incomplete read must still produce a complete report.
# The root runs with `set -euo pipefail`, and the init-evidence stages used to
# end on bare pipelines whose status pipefail could decide. These rows drive
# the whole command with a source that prints records and THEN fails:
#  - a journal that prints and exits nonzero (partially-readable journal, or
#    one killed by the 10s bound) yields an incomplete-read notice per unit,
#    the second unit's evidence, the trailing advisory and exit 0
#  - a display/redaction stage that fails on one OpenRC log yields that log's
#    notice, the other log's tail, the trailing advisory and exit 0
#  - a failing redaction stage never prints an unredacted line
# shellcheck disable=SC2034  # fixture globals are consumed by sourced helpers.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MT_ADMIN="$SCRIPT_DIR/../lunarwing-mt-admin.sh"

failures=0
pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }

# shellcheck source=../lunarwing-mt-admin.sh
source "$MT_ADMIN"

fixture="$(mktemp -d)"
trap 'rm -rf -- "$fixture"' EXIT
OPENRC_INITD_DIR="$fixture/init.d"
mkdir -p "$fixture/bin" "$fixture/logs" "$OPENRC_INITD_DIR"

say() { printf '%s\n' "$*"; }
sanitize_name() { printf '%s' "$1"; }
tenant_exists_in_registry() { [[ "$1" == alice ]]; }
ensure_container_runtime() { CONTAINER_RT=podman; MT_ROOTLESS=false; }
tenant_worker_enabled() { [[ "$2" == pebble ]]; }

# WI#1288: the init-system evidence. The fixture models a systemd host whose
# Quadlet task unit never started — the shape that leaves `podman logs` empty
# and made the original report undiagnosable from host-side output alone.
INIT_SYSTEM=systemd
ensure_init_system() { :; }
tenant_log_dir() { printf '%s/logs' "$fixture"; }
_user_manager_usable() { return 0; }
_systemctl_user() {  # <tenant> <verb> [args...]
  local verb="$2"
  printf '%s\n' "$*" >>"$fixture/systemctl.calls"
  case "$verb" in
    is-active) [[ "${3:-}" == "lunarwing-pebble-task-alice.service" ]] && { echo failed; return 3; }
                echo active; return 0 ;;
    show)       printf 'Result=exit-code\nExecMainStatus=125\nNRestarts=4\nActiveEnterTimestamp=n/a\n'; return 0 ;;
    *) return 1 ;;
  esac
}
# Both readers invoke external programs under timeout. Keep the real readers
# and filters, but run their tenant commands entirely inside the fixture.
id() {
  case "$*" in
    '-u alice') printf '4242\n' ;;
    -un) printf 'operator\n' ;;
    *) command id "$@" ;;
  esac
}
cat >"$fixture/bin/sudo" <<'SH'
#!/bin/sh
[ "$1 $2 $3" = '-n -u alice' ] || exit 64
export FIXTURE_TENANT="$3"
shift 3
exec "$@"
SH
cat >"$fixture/bin/journalctl" <<'SH'
#!/bin/sh
[ "$FIXTURE_TENANT" = alice ] && [ "$XDG_RUNTIME_DIR" = /run/user/4242 ] || exit 64
[ "$1 $2 $4 $5" = '--user -u --no-pager -n' ] || exit 64
printf '%s %s\n' "$3" "$6" >>"${0%/*}/journal.calls"
printf '%s\n' 'unit configured with AGENT_AUTH_TOKEN=journalTOKENvalue987'
printf 'task runner did not create /run/lunarwing-shared/runner/task-runner.sock after 120s trace=\001'
# WI#1294: a partially-readable journal — and one killed by the 10s bound —
# prints the records it managed to read and then exits nonzero. The fixture
# selects that shape per run; an empty value keeps the healthy journal.
exit "${FIXTURE_JOURNAL_RC:-0}"
SH
chmod +x "$fixture/bin/sudo" "$fixture/bin/journalctl"
export PATH="$fixture/bin:$PATH"

# Fixture runtime: pebble bridge exists and is running; its task container
# exists; every other lane is absent. The bridge log carries four
# credential-shaped values, none of which may reach the output, and one
# ordinary counter line that must; the task log carries a non-printable byte.
declare -A LOGS=(
  [lunarwing-pebble-alice]="listening on 127.0.0.1:20011
connecting ws://127.0.0.1:20011/ws/agent?token=s3cr3t
upstream request header Authorization: Bearer bearerTOKENvalue123456
env KIMI_API_KEY=apikeyVALUE7890 loaded
fetching https://alice:urlPASSw0rd@llm.example.invalid/v1/models
usage prompt_tokens=12 completion_tokens=40"
  [lunarwing-pebble-task-alice]=$'task runner ready\ntrace=\x01'
)
_CALLS=""
_ctr() {  # <tenant> [container] <verb> ...
  local name="$1"; shift
  if [[ "${1:-}" == container ]]; then shift; fi
  _CALLS+="$1:$*"$'\n'
  case "${1:-}" in
    inspect)
      local fmt="" container=""
      if [[ "${2:-}" == "-f" ]]; then fmt="${3:-}"; container="${4:-}"; else container="${2:-}"; fi
      [[ -n "${LOGS[$container]+set}" ]] || return 1
      if [[ -z "$fmt" ]]; then printf 'true\n'; return 0; fi
      printf 'true running sha256:abcdef0123456789\n'
      ;;
    logs)
      local tail="0" container="${*: -1}"
      [[ "${2:-}" == "--tail" ]] && tail="${3:-0}"
      [[ -n "${LOGS[$container]+set}" ]] || return 1
      # Preserve the missing final newline on both fixture streams.
      printf '%s' "${LOGS[$container]}" | tail -n "$tail"
      ;;
    *) return 1 ;;
  esac
}

out="$(worker_failure_log alice pebble 10)"

contains() { [[ "$out" == *"$2"* ]]; }
if contains x "enabled: true"; then pass "reports lane enablement"; else fail "reports lane enablement"; fi
if contains x "bridge container: lunarwing-pebble-alice running=true status=running image=sha256:abc"; then
  pass "reports the bridge container state and image"
else fail "reports the bridge container state and image"; printf '%s\n' "$out" >&2; fi
if contains x "--- last 10 log lines: lunarwing-pebble-alice ---"; then
  pass "reads the bridge container log"
else fail "reads the bridge container log"; fi
if contains x "--- last 10 log lines: lunarwing-pebble-task-alice ---"; then
  pass "reads the task container log too"
else fail "reads the task container log too"; fi

# WI#1288: the split-lane task container's own state is the evidence that
# separates "never started" from "started, then died" — a running bridge proves
# nothing about the published WSS port.
if contains x "task container: lunarwing-pebble-task-alice running=true status=running image=sha256:abc"; then
  pass "reports the task container state and image"
else fail "reports the task container state and image"; printf '%s\n' "$out" >&2; fi

# WI#1288: the init-system evidence. A Quadlet unit that never started leaves
# nothing in a container log, so the unit state and journal are the only
# host-side record of the boot.
if contains x "--- init-system evidence (systemd) ---"; then
  pass "reports the init-system evidence section"
else fail "reports the init-system evidence section"; printf '%s\n' "$out" >&2; fi
if contains x "unit lunarwing-pebble-alice.service: active=active"; then
  pass "reports the bridge unit's active state"
else fail "reports the bridge unit's active state"; printf '%s\n' "$out" >&2; fi
if contains x "unit lunarwing-pebble-task-alice.service: active=failed"; then
  pass "reports a failed task unit's active state"
else fail "reports a failed task unit's active state"; printf '%s\n' "$out" >&2; fi
if contains x "Result=exit-code" && contains x "ExecMainStatus=125" && contains x "NRestarts=4"; then
  pass "reports the unit's failure properties with their names"
else fail "reports the unit's failure properties with their names"; printf '%s\n' "$out" >&2; fi
if contains x "--- last 10 journal lines: lunarwing-pebble-task-alice.service ---"; then
  pass "reads the task unit's journal"
else fail "reads the task unit's journal"; printf '%s\n' "$out" >&2; fi
if contains x "task runner did not create /run/lunarwing-shared/runner/task-runner.sock after 120s"; then
  pass "prints the journal's split-lane refusal line"
else fail "prints the journal's split-lane refusal line"; printf '%s\n' "$out" >&2; fi
if contains x "AGENT_AUTH_TOKEN=[redacted]" && ! contains x "journalTOKENvalue987"; then
  pass "a credential in the journal is redacted"
else fail "a credential in the journal is redacted"; printf '%s\n' "$out" >&2; fi
# WI#882 (review AMJ-3): the key stays, the value does not.
expect_redacted() {  # <label> <text that must be there> <secret that must not>
  if contains x "$2" && ! contains x "$3"; then
    pass "$1"
  else
    fail "$1 (want '$2', must not contain '$3')"; printf '%s\n' "$out" >&2
  fi
}
expect_redacted "a token in a URL query is redacted" \
  "ws://127.0.0.1:20011/ws/agent?token=[redacted]" "s3cr3t"
expect_redacted "a bearer header is redacted" \
  "Authorization: [redacted]" "bearerTOKENvalue123456"
expect_redacted "an API-key assignment is redacted" \
  "KIMI_API_KEY=[redacted] loaded" "apikeyVALUE7890"
expect_redacted "a URL user part is redacted" \
  "https://[redacted]@llm.example.invalid/v1/models" "urlPASSw0rd"
if contains x "usage prompt_tokens=12 completion_tokens=40"; then
  pass "an ordinary counter line is left alone"
else fail "an ordinary counter line is left alone"; fi
if contains x "listening on 127.0.0.1:20011"; then
  pass "an ordinary line is printed unchanged"
else fail "an ordinary line is printed unchanged"; fi
if contains x "Redaction is best effort: read this output before pasting it anywhere public."; then
  pass "the output says that redaction is best effort"
else fail "the output says that redaction is best effort"; fi
if contains x "trace=%01"; then
  pass "a non-printable byte is escaped by the sanitizer"
else fail "a non-printable byte is escaped by the sanitizer (raw %01 leaked)"; fi

# When the filter cannot run, nothing unredacted is printed in its place.
sed() { return 1; }
out="$(worker_failure_log alice pebble 10)"
unset -f sed
if ! contains x "s3cr3t" && ! contains x "apikeyVALUE7890" && ! contains x "listening on 127.0.0.1:20011"; then
  pass "a failed redaction filter prints no log line"
else fail "a failed redaction filter prints no log line"; printf '%s\n' "$out" >&2; fi
if contains x "(the log of lunarwing-pebble-alice could not be read or redacted completely)"; then
  pass "a failed redaction filter is reported"
else fail "a failed redaction filter is reported"; printf '%s\n' "$out" >&2; fi

# Absent lane: the bridge container is named, no log read is attempted.
out="$(worker_failure_log alice opencode 5)"
if [[ "$out" == *"bridge container: absent (lunarwing-opencode-alice)"* ]]; then
  pass "an absent bridge container is named"
else fail "an absent bridge container is named"; printf '%s\n' "$out" >&2; fi
if [[ "$out" != *"log lines"* ]]; then pass "no log read for an absent container"; else fail "no log read for an absent container"; fi

# A persistent journal can outlive the user manager. Neither unit may issue
# live property requests while the manager is down.
: >"$fixture/systemctl.calls"
: >"$fixture/bin/journal.calls"
out="$(
  _user_manager_usable() { return 1; }
  worker_failure_log alice pebble 2
)"
if [[ ! -s "$fixture/systemctl.calls" ]] && contains x "lunarwing-pebble-alice.service state unknown" &&
   contains x "lunarwing-pebble-task-alice.service state unknown"; then
  pass "manager failure skips live state queries for both units"
else fail "manager failure skips live state queries for both units"; fi
if [[ "$(<"$fixture/bin/journal.calls")" == $'lunarwing-pebble-alice.service 2\nlunarwing-pebble-task-alice.service 2' ]] &&
   contains x "after 120s trace=%01"; then
  pass "both bounded tenant journals remain available without the manager"
else fail "both bounded tenant journals remain available without the manager"; fi
expect_redacted "journal redaction survives manager failure" "AGENT_AUTH_TOKEN=[redacted]" "journalTOKENvalue987"

: >"$fixture/bin/journal.calls"
out="$(
  _user_manager_usable() { return 1; }
  id() { return 1; }
  worker_failure_log alice pebble 2
)"
if [[ ! -s "$fixture/bin/journal.calls" ]] && contains x "cannot resolve the uid of 'alice'; journal not read"; then
  pass "a missing tenant account never falls back to the caller's journal"
else fail "a missing tenant account never falls back to the caller's journal"; fi

# WI#1294: a journal that prints the records it managed to read and THEN exits
# nonzero is the normal shape of a partially-readable journal, and of one killed
# by the 10s bound. It must yield a complete report, not a truncated one.
expect_complete_report() {  # <label> <expected incomplete-read notices> <output> <exit status>
  local label="$1" want="$2" text="$3" status="$4" got
  got="$(grep -c 'could not be read or redacted completely' <<<"$text" || true)"
  if (( status == 0 )) && [[ "$got" == "$want" ]] &&
     [[ "$text" == *'--- last 2 journal lines: lunarwing-pebble-task-alice.service ---'* ]] &&
     [[ "$text" == *'Redaction is best effort'* ]]; then
    pass "$label"
  else
    fail "$label (exit=$status, notices=$got, want=$want)"; printf '%s\n' "$text" >&2
  fi
}

for journal_rc in 1 124; do
  export FIXTURE_JOURNAL_RC="$journal_rc"
  report_status=0
  report="$(worker_failure_log alice pebble 2)" || report_status=$?
  unset FIXTURE_JOURNAL_RC
  expect_complete_report \
    "a journal that prints then exits $journal_rc still yields a complete report" \
    2 "$report" "$report_status"
  if [[ "$report" == *'journalTOKENvalue987'* ]]; then
    fail "a journal that exits $journal_rc never prints an unredacted value"
  else
    pass "a journal that exits $journal_rc never prints an unredacted value"
  fi
done

INIT_SYSTEM=openrc
: >"$OPENRC_INITD_DIR/lunarwing-pebble-alice"
: >"$OPENRC_INITD_DIR/lunarwing-pebble-task-alice-sup"
log="$fixture/logs/pebble-babysitter.log"
err="$fixture/logs/pebble-babysitter.err"
# Put two complete lines at the 1 MiB boundary. After appending, a tail of
# the first MiB would still print this pair as the latest startup evidence.
boundary=$'\nold-001\nold-002\n'
printf '%-*s%s' "$((1048576 - ${#boundary}))" earlier-record "$boundary" >"$log"
printf 'last failure trace=\001 token=syntheticOPENRCvalue' >"$err"
out="$(worker_failure_log alice pebble 2)"
if contains x "unit lunarwing-pebble-alice: installed" && contains x "unit lunarwing-pebble-task-alice: absent" &&
   contains x "unit lunarwing-pebble-alice-sup: absent" && contains x "unit lunarwing-pebble-task-alice-sup: installed"; then
  pass "OpenRC reports both worker units and supervisors"
else fail "OpenRC reports both worker units and supervisors"; fi
if contains x "last 2 lines: $log" && contains x "old-001" && contains x "old-002" && ! contains x "earlier-record"; then
  pass "a complete 1 MiB babysitter log prints the requested tail"
else fail "a complete 1 MiB babysitter log prints the requested tail"; fi
expect_redacted "unterminated babysitter error is escaped and redacted" \
  "last failure trace=%01 token=[redacted]" "syntheticOPENRCvalue"

printf 'new-1\nnew-2\n' >>"$log"
out="$(worker_failure_log alice pebble 2)"
if contains x "pebble-babysitter.log exceeds 1 MiB; tail unavailable" &&
   ! contains x "last 2 lines: $log" && ! contains x "old-001" && ! contains x "old-002" &&
   contains x "last failure trace=%01 token=[redacted]"; then
  pass "an oversized log reports no stale tail and leaves the other log readable"
else fail "an oversized log reports no stale tail and leaves the other log readable"; fi

rm -f -- "$log" "$err"
printf 'symlink target\n' >"$fixture/target"
ln -s "$fixture/target" "$log"
mkfifo "$err"
out="$(worker_failure_log alice pebble 2)"
if contains x "no readable pebble-babysitter.log" && contains x "no readable pebble-babysitter.err" &&
   ! contains x "symlink target"; then
  pass "OpenRC refuses symlinks and FIFOs"
else fail "OpenRC refuses symlinks and FIFOs"; fi

# WI#1294: a display/redaction stage that fails must report the affected log as
# incomplete and still read the other one — the report is evidence, so a failing
# stage cannot be allowed to end it under `set -euo pipefail`. Run in a subshell
# with the redactor's `sed` made to fail, so both the log section and the notice
# for every file are checked in one report.
# The case above left `$log` a symlink and `$err` a FIFO; replace both before
# writing, or the write itself blocks on a FIFO with no reader.
rm -f -- "$log" "$err"
printf 'boot ok AGENT_AUTH_TOKEN=openrcTOKENvalue555\n' >"$log"
printf 'supervisor gave up after 5 tries\n' >"$err"
openrc_report_status=0
out="$(
  sed() { return 2; }
  worker_failure_log alice pebble 2
)" || openrc_report_status=$?
if (( openrc_report_status == 0 )) &&
   contains x "(pebble-babysitter.log could not be read or redacted completely)" &&
   contains x "(pebble-babysitter.err could not be read or redacted completely)" &&
   contains x "--- last 2 lines: $log ---" && contains x "--- last 2 lines: $err ---" &&
   ! contains x "openrcTOKENvalue555" && ! contains x "boot ok" &&
   ! contains x "supervisor gave up" &&
   contains x "Redaction is best effort"; then
  pass "a failing display stage reports every gap and still completes the report"
else
  fail "a failing display stage reports every gap and still completes the report (exit=$openrc_report_status)"
  printf '%s\n' "$out" >&2
fi

# Argument validation happens before any runtime call.
_CALLS=""
if ( worker_failure_log alice nosuchlane 5 ) >/dev/null 2>&1; then
  fail "an unknown lane is refused"
else pass "an unknown lane is refused"; fi
if [[ -z "$_CALLS" ]]; then pass "lane refusal happens before any runtime call"; else
  fail "lane refusal happens before any runtime call (calls: $_CALLS)"; fi

_CALLS=""
if ( worker_failure_log alice pebble zero ) >/dev/null 2>&1; then
  fail "a non-numeric line count is refused"
else pass "a non-numeric line count is refused"; fi
if [[ -z "$_CALLS" ]]; then pass "line-count refusal happens before any runtime call"; else
  fail "line-count refusal happens before any runtime call (calls: $_CALLS)"; fi

if ( worker_failure_log bob pebble ) >/dev/null 2>&1; then
  fail "an unknown tenant is refused"
else pass "an unknown tenant is refused"; fi

(( failures == 0 )) || exit 1
printf 'ALL TESTS PASSED\n'
