#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MT_ADMIN="$SCRIPT_DIR/../lunarwing-mt-admin.sh"
# shellcheck source=../lunarwing-mt-admin.sh
source "$MT_ADMIN"

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
failures=0

pass() { printf 'PASS: %s\n' "$1"; }
fail() { printf 'FAIL: %s\n' "$1"; failures=$((failures + 1)); }
assert_contains() {
  local file="$1" expected="$2" label="$3"
  if grep -Fq -- "$expected" "$file"; then pass "$label"; else fail "$label"; fi
}
assert_not_contains() {
  local file="$1" unexpected="$2" label="$3"
  if grep -Fq -- "$unexpected" "$file"; then fail "$label"; else pass "$label"; fi
}

tenant_env_dir() { printf '%s/env\n' "$fixture"; }
tenant_state_dir() { printf '%s/state\n' "$fixture"; }
tenant_lw_root() { printf '%s/home/lunarwing\n' "$fixture"; }
tenant_home() { printf '%s/home\n' "$fixture"; }
tenant_quadlet_dir() { printf '%s/quadlets\n' "$fixture"; }
tenant_run_dir() { printf '%s/run\n' "$fixture"; }
# WI#446 (run-174 LW-3): the config-hash sidecar lives in root-owned host
# state; the harness points it at the fixture.
# shellcheck disable=SC2034  # read by the sourced _hash_dir
CONTAINER_HASH_DIR="$fixture/container-hashes"
tenant_exists_in_registry() { return 0; }
_ctr() { return 1; }
chown() { CHOWN_CALL="$*"; }
# This fixture's tenant is the invoking account in CI (root). The CI image
# does not include sudo; execute only root-targeted fixture commands directly.
sudo() {
  [[ "${1:-}" == -u && "${2:-}" == root ]] || return 1
  shift 2
  "$@"
}

mkdir -p "$fixture/env" "$fixture/state" "$fixture/home/lunarwing"
# WI#424 control 1: `render_worker_quadlet` refuses to render without prepared
# egress state (production always runs `prepare_worker_egress` first). This
# harness renders the Quadlet directly, so it seeds the same fixture contract
# the image-contract and lifecycle harnesses use: a recorded subnet plus a
# static-hosts file under a fixture egress dir.
# shellcheck disable=SC2034  # read by the sourced egress helpers
WORKER_EGRESS_DIR="$fixture/egress"
mkdir -p "$WORKER_EGRESS_DIR"
printf 'SUBNET=10.89.10.0/24\n' >"$WORKER_EGRESS_DIR/root.conf"
: >"$WORKER_EGRESS_DIR/root.hosts"
# The tenant-side readers/writers require a private env parent (and a private
# env file) owned by the fixture tenant, which is the invoking root account.
chmod 700 "$fixture/env"
env_file="$fixture/env/lunarwing.env"
cat >"$env_file" <<'EOF'
GATEWAY_AUTH_TOKEN=gate%token
KIMI_MODEL=old-model
KIMI_BASE_URL=https://old.example/v1
KIMI_API_KEY=old%key
KIMI_CODE_LLM_HEADERS_TIMEOUT_MS=123456
EOF
chmod 600 "$env_file"

configure_kimi root new-model '' ''
assert_contains "$env_file" 'KIMI_MODEL=new-model' 'configure-kimi updates selected model'
# WI#330: base URLs are written with the production quoting; decode to compare.
if [[ "$(_read_env_value "$env_file" KIMI_BASE_URL)" == 'https://old.example/v1' ]]; then
  pass 'configure-kimi preserves omitted base URL'
else
  fail 'configure-kimi preserves omitted base URL'
fi
if [[ "$(_read_env_value "$env_file" KIMI_API_KEY)" == 'old%key' ]]; then
  pass 'configure-kimi preserves omitted API key'
else
  fail 'configure-kimi changed omitted API key'
fi

tenant_worker_enabled() { return 1; }
ports_get() { fail 'unselected Kimi queried port'; return 1; }
rm -f "$fixture/state/config.toml"
ensure_external_worker_config root kimi kimi_wss
if [[ ! -e "$fixture/state/config.toml" ]]; then
  pass 'unselected Kimi emits no daemon config'
else
  fail 'unselected Kimi emitted daemon config'
fi

ports_get() {
  case "$2" in
    kimi_wss) printf '12001\n' ;;
    kimi_health) printf '12002\n' ;;
    opencode_wss) printf '11001\n' ;;
    opencode_health) printf '11002\n' ;;
    opencode2_wss) printf '13001\n' ;;
    opencode2_health) printf '13002\n' ;;
    pebble_wss) printf '14001\n' ;;
    pebble_health) printf '14002\n' ;;
  esac
}
tenant_worker_enabled() { return 0; }
ensure_external_worker_config root kimi kimi_wss
assert_contains "$fixture/state/config.toml" 'timeout_ms = 14400000' \
  'new Kimi tenant defaults to four-hour timeout'
ensure_external_worker_config root opencode opencode_wss
assert_contains "$fixture/state/config.toml" 'timeout_ms = 3600000' \
  'other worker lanes retain one-hour timeout'
assert_contains "$fixture/state/config.toml" 'timeout_ms = 14400000' \
  'repeated provisioning preserves Kimi timeout'

# WI#324 KL-15(a): configure-worker-tools renders the proxied-tool grant into
# the tenant's daemon config — the surface a rebuilt worker image was missing
# (deny-by-default left every proxied call refused with no way to opt in).
CFG="$fixture/state/config.toml"
WORKER_BLOCK() {  # <worker> — prints that worker's block body from its name line
  local worker="$1"
  awk -v w="$worker" '
    /^\[\[sandbox\.external_workers\]\][[:space:]]*$/ { if (emit) emit = 0; inblk = 1; next }
    /^\[/ { inblk = 0; emit = 0; next }
    inblk && $0 == "name = \"" w "\"" { emit = 1; print; next }
    emit { print }
  ' "$CFG"
}
KIMI_BLOCK() { WORKER_BLOCK kimi; }
OPENCODE_BLOCK() { WORKER_BLOCK opencode; }

set_external_worker_tool_allowlist root kimi "memory_read,memory_write"
if grep -Fq 'tool_allowlist = ["memory_read", "memory_write"]' <<<"$(KIMI_BLOCK)"; then
  pass 'worker tool grant lands inside the kimi block'
else
  fail 'worker tool grant missing from the kimi block'
fi
if grep -Fq 'tool_allowlist' <<<"$(OPENCODE_BLOCK)"; then
  fail 'worker tool grant leaked into another worker block'
else
  pass 'worker tool grant stays scoped to the named worker'
fi
if [[ "$(grep -c '^tool_allowlist = ' "$CFG")" -eq 1 ]]; then
  pass 'grant insert produces exactly one tool_allowlist key'
else
  fail 'grant insert produced the wrong key count'
fi

set_external_worker_tool_allowlist root kimi "memory_read,memory_write"
if [[ "$(grep -c '^tool_allowlist = ' "$CFG")" -eq 1 ]] \
  && grep -Fq 'tool_allowlist = ["memory_read", "memory_write"]' <<<"$(KIMI_BLOCK)"; then
  pass 're-running the same grant is idempotent'
else
  fail 're-running the same grant duplicated or changed the key'
fi

set_external_worker_tool_allowlist root kimi "gitlab_tool,knowledge_search"
grep -Fq 'tool_allowlist = ["gitlab_tool", "knowledge_search"]' <<<"$(KIMI_BLOCK)" \
  && pass 'changing the grant rewrites the existing key' \
  || fail 'changing the grant did not rewrite the key'

if ( set_external_worker_tool_allowlist root kimi none ) >/dev/null 2>&1 \
  && ! grep -Fq 'tool_allowlist' "$CFG"; then
  pass "clearing with 'none' removes the grant (deny-by-default restored)"
else
  fail "clearing with 'none' left a tool_allowlist behind"
fi
if ( set_external_worker_tool_allowlist root kimi none ) >/dev/null 2>&1 \
  && ! grep -Fq 'tool_allowlist' "$CFG"; then
  pass "clearing an absent grant is a no-op"
else
  fail "clearing an absent grant misbehaved"
fi

if ( set_external_worker_tool_allowlist root kimi "shell" ) >/dev/null 2>&1; then
  fail 'non-phase-1 tool name was accepted'
else
  pass 'non-phase-1 tool name is refused'
fi
grep -Fq 'tool_allowlist' "$CFG" \
  && fail 'refused grant still wrote a key' \
  || pass 'refused grant leaves config untouched'
if ( set_external_worker_tool_allowlist root kimi "memory_read,memory_read" ) >/dev/null 2>&1; then
  fail 'duplicate tool entry was accepted'
else
  pass 'duplicate tool entry is refused'
fi
if ( set_external_worker_tool_allowlist root nanocode "memory_read" ) >/dev/null 2>&1; then
  fail 'unknown worker name was accepted'
else
  pass 'unknown worker name is refused'
fi

# A cron-mode worker never keeps a worker-level list (stripped at load,
# MR !1549 EF-1) — the command must refuse the grant outright.
cron_dir="$fixture/cron-state"
real_tenant_state_dir() { printf '%s/state\n' "$fixture"; }
tenant_state_dir() { printf '%s\n' "$cron_dir"; }
mkdir -p "$cron_dir"
cat >"$cron_dir/config.toml" <<'EOF'
[[sandbox.external_workers]]
name = "kimi"
url = "ws://127.0.0.1:12001/ws/agent"
mode = "cron"
EOF
if ( set_external_worker_tool_allowlist root kimi "memory_read" ) >/dev/null 2>&1; then
  fail 'cron-mode worker accepted a worker-level grant'
else
  pass 'cron-mode worker refuses a worker-level grant'
fi
grep -Fq 'tool_allowlist' "$cron_dir/config.toml" \
  && fail 'refused cron grant still wrote a key' \
  || pass 'refused cron grant leaves config untouched'
# Minimal block without timeout_ms: the grant inserts after the url line.
cat >"$cron_dir/config.toml" <<'EOF'
[[sandbox.external_workers]]
name = "kimi"
url = "ws://127.0.0.1:12001/ws/agent"
EOF
set_external_worker_tool_allowlist root kimi "knowledge_get_topic"
if awk 'found_url && /^tool_allowlist = \["knowledge_get_topic"\]$/ {ok=1} /^url = /{found_url=1} END{exit ok?0:1}' \
  "$cron_dir/config.toml"; then
  pass 'grant inserts after url when timeout_ms is absent'
else
  fail 'grant insert without timeout_ms misplaced'
fi

# Run-171 (note #10468) LM-1..LM-4: the grant editor runs on parsed TOML.
kimi_list_json() {  # prints the kimi entry's tool_allowlist as JSON, or "absent"
  python3 - "$1" <<'PY'
import json, sys, tomllib
with open(sys.argv[1], "rb") as handle:
    data = tomllib.load(handle)
for entry in data.get("sandbox", {}).get("external_workers", []):
    if entry.get("name") == "kimi":
        print(json.dumps(entry.get("tool_allowlist", "absent")))
        break
PY
}
toml_parses() { python3 -c 'import sys, tomllib; tomllib.load(open(sys.argv[1], "rb"))' "$1" 2>/dev/null; }
write_save_toml_shape() {  # the daemon's settings write-back puts each element on its own line
  cat >"$cron_dir/config.toml" <<'EOF'
[[sandbox.external_workers]]
name = "kimi"
url = "ws://127.0.0.1:12001/ws/agent"
timeout_ms = 3600000
tool_allowlist = [
    "memory_read",
    "memory_write",
]

[[sandbox.external_workers]]
name = "opencode"
url = "ws://127.0.0.1:11001/ws/agent"
timeout_ms = 3600000
tool_allowlist = [
    "knowledge_search",
]
EOF
}
# LM-1: replace on the save_toml shape.
write_save_toml_shape
( set_external_worker_tool_allowlist root kimi "knowledge_search" ) && lm1_rc=0 || lm1_rc=$?
if [[ "$lm1_rc" -eq 0 && "$(grep -c '^tool_allowlist' "$cron_dir/config.toml")" -eq 2 ]] \
  && grep -Fqx 'tool_allowlist = ["knowledge_search"]' "$cron_dir/config.toml" \
  && ! grep -Fq '    "memory_read",' "$cron_dir/config.toml"; then
  pass 'multi-line grant (save_toml shape) is replaced as a whole'
else
  fail 'multi-line grant (save_toml shape) left orphan lines or lost the key'
fi
toml_parses "$cron_dir/config.toml" && pass 'replaced config is valid TOML' || fail 'replaced config is not valid TOML'
[[ "$(kimi_list_json "$cron_dir/config.toml")" == '["knowledge_search"]' ]] \
  && pass 'parsed kimi grant equals the request' || fail 'parsed kimi grant differs from the request'
grep -Fq '    "knowledge_search",' "$cron_dir/config.toml" \
  && pass 'other worker entries are untouched by the replace' || fail 'the replace touched another worker entry'
# LM-1: clear on the save_toml shape.
write_save_toml_shape
( set_external_worker_tool_allowlist root kimi none ) && lm1_rc=0 || lm1_rc=$?
if [[ "$lm1_rc" -eq 0 && "$(grep -c '^tool_allowlist' "$cron_dir/config.toml")" -eq 1 ]] \
  && ! grep -Fq '    "memory_read",' "$cron_dir/config.toml" \
  && [[ "$(kimi_list_json "$cron_dir/config.toml")" == '"absent"' ]]; then
  pass 'multi-line grant (save_toml shape) is removed as a whole'
else
  fail 'clearing a multi-line grant left orphan lines'
fi
toml_parses "$cron_dir/config.toml" && pass 'cleared config is valid TOML' || fail 'cleared config is not valid TOML'
# LM-1: the design doc's two-line shape.
cat >"$cron_dir/config.toml" <<'EOF'
[[sandbox.external_workers]]
name = "kimi"
url = "ws://127.0.0.1:12001/ws/agent"
tool_allowlist = ["memory_read", "memory_write", "knowledge_search",
                  "knowledge_submit_note", "knowledge_get_topic", "gitlab_tool"]
EOF
( set_external_worker_tool_allowlist root kimi "memory_read" ) && lm1_rc=0 || lm1_rc=$?
[[ "$lm1_rc" -eq 0 ]] && toml_parses "$cron_dir/config.toml" && [[ "$(kimi_list_json "$cron_dir/config.toml")" == '["memory_read"]' ]] \
  && pass 'two-line grant (design-doc shape) is replaced as a whole' || fail 'two-line grant (design-doc shape) was torn'
# LM-3: mode = "cron" ahead of the name line is still refused.
cat >"$cron_dir/config.toml" <<'EOF'
[[sandbox.external_workers]]
mode = "cron"
name = "kimi"
url = "ws://127.0.0.1:12001/ws/agent"
EOF
cp "$cron_dir/config.toml" "$fixture/lm3-before.toml"
lm3_out="$( ( set_external_worker_tool_allowlist root kimi "memory_read" ) 2>&1 )" && lm3_rc=0 || lm3_rc=$?
[[ "$lm3_rc" -ne 0 && "$lm3_out" == *'mode = "cron"'* ]] \
  && pass 'cron-mode worker is refused whatever the key order' || fail "cron-mode worker with mode before name was accepted: [$lm3_out]"
cmp -s "$cron_dir/config.toml" "$fixture/lm3-before.toml" && pass 'refused cron (key order) leaves config untouched' || fail 'refused cron (key order) modified the config'
# LM-3: a non-cron entry sharing a cron worker's endpoint is refused (EV-1).
cat >"$cron_dir/config.toml" <<'EOF'
[[sandbox.external_workers]]
name = "kimi"
url = "ws://127.0.0.1:12001/ws/agent"

[[sandbox.external_workers]]
name = "opencode2"
url = "ws://127.0.0.1:12001/ws/agent"
mode = "cron"
EOF
cp "$cron_dir/config.toml" "$fixture/lm3b-before.toml"
lm3_out="$( ( set_external_worker_tool_allowlist root kimi "memory_read" ) 2>&1 )" && lm3_rc=0 || lm3_rc=$?
[[ "$lm3_rc" -ne 0 && "$lm3_out" == *'shares its endpoint'* ]] \
  && pass 'shared cron endpoint is refused' || fail "shared cron endpoint was accepted: [$lm3_out]"
cmp -s "$cron_dir/config.toml" "$fixture/lm3b-before.toml" && pass 'refused shared endpoint leaves config untouched' || fail 'refused shared endpoint modified the config'
# LM-4: a worker named only outside [[sandbox.external_workers]] dies with a message.
cat >"$cron_dir/config.toml" <<'EOF'
[[mcp_servers]]
name = "kimi"
url = "http://127.0.0.1:1/"
EOF
lm4_out="$( ( set_external_worker_tool_allowlist root kimi "memory_read" ) 2>&1 )" && lm4_rc=0 || lm4_rc=$?
[[ "$lm4_rc" -ne 0 && "$lm4_out" == *'is not configured'* ]] \
  && pass 'worker named only in another table is refused with a message' || fail "worker in another table: rc=$lm4_rc out=[$lm4_out]"
printf 'this = is = not toml\n' >"$cron_dir/config.toml"
lm4_out="$( ( set_external_worker_tool_allowlist root kimi "memory_read" ) 2>&1 )" && lm4_rc=0 || lm4_rc=$?
[[ "$lm4_rc" -ne 0 && "$lm4_out" == *'not valid TOML'* ]] \
  && pass 'an invalid config is refused with a message' || fail "invalid config: rc=$lm4_rc out=[$lm4_out]"
# LM-2: the config is staged as the tenant before any check reads it. A
# symlinked config the tenant cannot read (modelled by a tenant_cat that
# denies symlinks — the invoking user may be root) is refused up front; no
# root-side grep/awk ever saw the target.
lm2_orig_tenant_cat="$(declare -f tenant_cat)"
tenant_cat() { if [[ -L "$2" ]]; then return 1; fi; cat -- "$2"; }
# The link target names a DIFFERENT worker: a root-side grep of the live path
# would wrongly report "not configured", the tenant-side staging refuses first.
printf '[[sandbox.external_workers]]\nname = "opencode"\nurl = "ws://127.0.0.1:1/ws/agent"\n' >"$fixture/lm2-foreign.toml"
rm -f "$cron_dir/config.toml"
ln -s "$fixture/lm2-foreign.toml" "$cron_dir/config.toml"
lm2_out="$( ( set_external_worker_tool_allowlist root kimi "memory_read" ) 2>&1 )" && lm2_rc=0 || lm2_rc=$?
if [[ "$lm2_rc" -ne 0 && "$lm2_out" == *'could not read the tenant config'* && "$lm2_out" != *'is not configured'* ]]; then
  pass 'symlinked config is refused at the tenant-side staging, before any check'
else
  fail "symlinked config: rc=$lm2_rc out=[$lm2_out]"
fi
grep -Fq 'tool_allowlist' "$fixture/lm2-foreign.toml" && fail 'symlinked config refusal wrote through the link' || pass 'symlinked config refusal leaves the link target untouched'
rm -f "$cron_dir/config.toml"
eval "$lm2_orig_tenant_cat"
tenant_state_dir() { real_tenant_state_dir; }

# CLI surface: exact-arity dispatch and forwarding. The harness may run as a
# non-root account here; the dispatcher's require_root is stubbed for these
# forwarding checks only (the library calls above exercise the function body
# directly, as every other configure-* test in this file does).
require_root() { :; }
set_external_worker_tool_allowlist() { CAPTURED_TOOLS="$*"; }
CAPTURED_TOOLS=''
main configure-worker-tools root kimi none
if [[ "$CAPTURED_TOOLS" == 'root kimi none' ]]; then
  pass 'configure-worker-tools forwards tenant, worker, and list'
else
  fail "configure-worker-tools forwarded wrong args: [$CAPTURED_TOOLS]"
fi
if ( main configure-worker-tools root kimi ) >/dev/null 2>&1; then
  fail 'configure-worker-tools accepted a missing list argument'
else
  pass 'configure-worker-tools enforces its arity'
fi
help_output_tools="$(usage)"
if [[ "$help_output_tools" == *'configure-worker-tools'* ]]; then
  pass 'help documents configure-worker-tools'
else
  fail 'help omits configure-worker-tools'
fi

MT_ROOTLESS=true
render_worker_quadlet root kimi 8443
quadlet="$fixture/quadlets/lunarwing-kimi-root.container"
assert_contains "$quadlet" 'UserNS=keep-id:uid=10002,gid=10002' 'systemd Kimi keeps rootless UID mapping'
assert_contains "$quadlet" "EnvironmentFile=$fixture/env/kimi-runtime.env" 'systemd Kimi loads protected runtime env'
# WI#206: the kimi lane must not mount the tenant SSH-agent socket or expose
# SSH_AUTH_SOCK, and must set no-new-privileges.
assert_not_contains "$quadlet" 'ssh-agent.sock' 'systemd Kimi quadlet has no SSH agent mount (WI#206)'
assert_not_contains "$quadlet" 'SSH_AUTH_SOCK' 'systemd Kimi quadlet has no SSH_AUTH_SOCK env (WI#206)'
assert_contains "$quadlet" 'PodmanArgs=--security-opt=no-new-privileges' 'systemd Kimi quadlet sets no-new-privileges (WI#206)'
assert_contains "$quadlet" '--cap-drop=ALL' 'systemd Kimi bridge drops all capabilities (WI#454)'
assert_not_contains "$quadlet" '--cap-add=' 'systemd Kimi bridge adds no capabilities (WI#454)'
assert_contains "$quadlet" 'User=10102:10002' 'systemd Kimi bridge uses its distinct non-root uid (WI#454)'
assert_contains "$quadlet" 'Environment=LUNARWING_CONTAINER_ROLE=split-bridge' 'systemd Kimi bridge role is explicit (WI#454)'
assert_contains "$fixture/quadlets/lunarwing-kimi-task-root.container" 'User=10002:10002' 'systemd Kimi task uses its non-root uid (WI#454)'
assert_contains "$fixture/quadlets/lunarwing-kimi-task-root.container" 'Environment=LUNARWING_CONTAINER_ROLE=split-task' 'systemd Kimi task role is explicit (WI#454)'
assert_not_contains "$quadlet" 'SecurityOpt=' 'systemd Kimi quadlet avoids unsupported SecurityOpt key'
# Non-kimi lanes mount only the socket directory (restart-safe), read-only so
# a compromised worker cannot unlink/rebind the host agent socket (WI#226).
for lane in opencode opencode2 pebble; do
  render_worker_quadlet root "$lane" 8443
  task_quadlet="$fixture/quadlets/lunarwing-${lane}-task-root.container"
  assert_contains "$task_quadlet" 'Volume='"$fixture"'/run/ssh-agent:/tmp/ssh-agent:ro,z' \
    "$lane task quadlet mounts the ssh-agent directory read-only"
  assert_contains "$task_quadlet" 'Environment=SSH_AUTH_SOCK=/tmp/ssh-agent/ssh-agent.sock' \
    "$lane task quadlet points SSH_AUTH_SOCK inside the mounted directory"
  assert_not_contains "$task_quadlet" 'Volume='"$fixture"'/run/ssh-agent:/tmp/ssh-agent:z' \
    "$lane task quadlet does not mount the agent directory read-write"
  assert_not_contains "$fixture/quadlets/lunarwing-${lane}-root.container" 'SSH_AUTH_SOCK' \
    "$lane bridge quadlet has no task SSH credential"
done
# WI#454: every bridge uses the same non-root, no-capability contract.
KW3_QUADLET_ARGS='PodmanArgs=--security-opt=no-new-privileges --cap-drop=ALL'
for lane in kimi opencode opencode2 pebble; do
  assert_contains "$fixture/quadlets/lunarwing-${lane}-root.container" \
    "$KW3_QUADLET_ARGS" \
    "$lane bridge quadlet carries the exact non-root capability drop (WI#454)"
  assert_not_contains "$fixture/quadlets/lunarwing-${lane}-root.container" \
    '--cap-add=' \
    "$lane bridge quadlet adds no capabilities (WI#454)"
done

# WI#400 (run-170 LP-11): the keep-id mapping was pinned only for kimi above
# and on the pebble imperative path (image-contract harness) — pin the
# Quadlet UserNS= line for the other two split lanes as well.
assert_contains "$fixture/quadlets/lunarwing-opencode-root.container" \
  'UserNS=keep-id:uid=10001,gid=10001' \
  'opencode quadlet carries the keep-id task-uid mapping (WI#400 LP-11)'
assert_contains "$fixture/quadlets/lunarwing-pebble-root.container" \
  'UserNS=keep-id:uid=10004,gid=10004' \
  'pebble quadlet carries the keep-id task-uid mapping (WI#400 LP-11)'
# Quadlet's full-file hash must also notice the mount policy change.
worker_quadlet="$fixture/quadlets/lunarwing-opencode-task-root.container"
legacy_quadlet="$fixture/quadlets/legacy-rw.container"
sed 's#ssh-agent:ro,z#ssh-agent:z#' "$worker_quadlet" > "$legacy_quadlet"
_store_container_hash root old-quadlet "$legacy_quadlet"
if _container_config_changed root old-quadlet "$worker_quadlet"; then
  pass 'quadlet legacy RW mount triggers recreation'
else
  fail 'quadlet legacy RW mount survived config check'
fi
render_worker_quadlet root kimi 8443
minted="$(sed -n 's/^WORKER_AUTH_TOKEN=//p' "$env_file" | tail -1)"
if [[ -n "$minted" && "$minted" != "gate%token" ]]; then
  pass 'missing scoped token is minted and persisted (WI#210)'
else
  fail "worker credential was not minted: [$minted]"
fi
assert_contains "$fixture/env/kimi-runtime.env" "AGENT_AUTH_TOKEN=$minted" 'runtime env carries the scoped worker credential'
assert_not_contains "$fixture/env/kimi-runtime.env" 'AGENT_AUTH_TOKEN=gate%token' 'runtime env never carries the gateway bearer'
assert_contains "$fixture/env/kimi-runtime.env" 'KIMI_API_KEY=old%key' 'runtime env preserves Kimi API key literally'
assert_contains "$fixture/env/kimi-runtime.env" 'KIMI_CODE_LLM_HEADERS_TIMEOUT_MS=123456' 'runtime env forwards the operator LLM timeout (WI#477)'
if [[ "$(stat -c '%a' "$fixture/env/kimi-runtime.env")" == "600" ]]; then
  pass 'Kimi runtime env is private'
else
  fail 'Kimi runtime env mode is not 600'
fi
if ! grep -Fq 'old%key' "$quadlet"; then
  pass 'systemd unit does not inline Kimi API key'
else
  fail 'systemd unit exposes Kimi API key'
fi
if [[ "$(stat -c '%a' "$fixture/home/lunarwing/kimi-workspace")" == "2770" ]]; then
  pass 'rootless Kimi workspace is private and setgid'
else
  fail 'rootless Kimi workspace mode is not 2770'
fi

# Override consumed by sourced workspace preparation.
# shellcheck disable=SC2034
MT_ROOTLESS=false
CHOWN_CALL=''
prepare_worker_workspace root kimi >/dev/null
if [[ "$CHOWN_CALL" == "--no-dereference 10002:10002 ." ]]; then
  pass 'rootful Kimi workspace uses image UID and GID'
else
  fail "rootful Kimi workspace ownership wrong: $CHOWN_CALL"
fi

CHOWN_CALL=''
prepare_worker_workspace root opencode >/dev/null
if [[ "$CHOWN_CALL" == "--no-dereference 10001:10001 ." ]]; then
  pass 'rootful OpenCode workspace uses image UID and GID'
else
  fail "rootful OpenCode workspace ownership wrong: $CHOWN_CALL"
fi

# ── WI#453: the workspace sits in the tenant-controlled ~/lunarwing chain, so
# root must never create or chown through it. A tenant-planted symlink at the
# workspace (or at a parent component) must be refused, with no chown run.
wi453_target="$fixture/home/outside-wi453"
command mkdir -p "$wi453_target"
command rm -rf -- "$fixture/home/lunarwing/kimi-workspace"
command ln -s "$wi453_target" "$fixture/home/lunarwing/kimi-workspace"
CHOWN_CALL=''
if prepare_worker_workspace root kimi >/dev/null 2>&1; then
  fail 'prepare_worker_workspace accepted a symlinked workspace (WI#453)'
else
  pass 'prepare_worker_workspace refuses a symlinked workspace (WI#453)'
fi
if [[ -z "$CHOWN_CALL" ]]; then
  pass 'symlinked workspace refusal runs no chown (WI#453)'
else
  fail "symlinked workspace refusal ran chown: $CHOWN_CALL"
fi
if [[ "$(stat -c %u "$wi453_target" 2>/dev/null || printf -- -1)" \
    == "$(stat -c %u "$fixture/home" 2>/dev/null || printf -- -2)" ]]; then
  pass 'symlink redirect target was not chowned (WI#453)'
else
  fail 'symlink redirect leaked an ownership change to the target (WI#453)'
fi
command rm -f -- "$fixture/home/lunarwing/kimi-workspace"
command rm -rf -- "$wi453_target"
unset wi453_target

# A symlinked parent component must also be refused (the tenant_mkdir_p
# ancestor walk), and the helper must not have created anything behind it.
wi453_real="$fixture/home/wi453-real"
command mkdir -p "$wi453_real"
command rm -rf -- "$fixture/home/lunarwing"
command ln -s "$wi453_real" "$fixture/home/lunarwing"
CHOWN_CALL=''
if prepare_worker_workspace root kimi >/dev/null 2>&1; then
  fail 'prepare_worker_workspace accepted a symlinked parent (WI#453)'
else
  pass 'prepare_worker_workspace refuses a symlinked parent (WI#453)'
fi
if [[ -n "$CHOWN_CALL" ]]; then
  fail "symlinked parent refusal ran chown: $CHOWN_CALL"
else
  pass 'symlinked parent refusal runs no chown (WI#453)'
fi
if [[ -e "$wi453_real/kimi-workspace" || -L "$wi453_real/kimi-workspace" ]]; then
  fail 'symlinked parent refusal left a workspace behind the link (WI#453)'
else
  pass 'symlinked parent refusal leaves nothing behind the link (WI#453)'
fi
command rm -f -- "$fixture/home/lunarwing"
command mkdir -p "$fixture/home/lunarwing"
command rm -rf -- "$wi453_real"
unset wi453_real

# NR-1 (run-206 review of !1887): if the leaf is swapped for a symlink
# between the pre-cd path checks and `command cd -- "$workspace_dir"`, `cd`
# follows the link. The post-cd `pwd -P` + `stat -c %u .` gate must refuse
# before any chown or chmod runs, restore the caller's PWD, and leave the
# decoy's mode and owner untouched.
nr1_decoy="$fixture/nr1-decoy"
command mkdir -p "$nr1_decoy"
command chmod 700 "$nr1_decoy"
command rm -rf -- "$fixture/home/lunarwing/kimi-workspace"
stat() {
  command stat "$@"
  if [[ "${3:-}" == "$fixture/home/lunarwing" ]]; then
    command rm -rf -- "$fixture/home/lunarwing/kimi-workspace"
    command ln -s "$nr1_decoy" "$fixture/home/lunarwing/kimi-workspace"
  fi
}
CHOWN_CALL=''
nr1_saved_pwd="$PWD"
nr1_rc=0
nr1_out="$(prepare_worker_workspace root kimi 2>&1)" || nr1_rc=$?
unset -f stat
if [[ "$nr1_rc" -eq 1 && "$nr1_out" == *'redirected or changed owner on enter'* ]]; then
  pass 'NR-1: post-check pre-cd symlink swap is refused on enter'
else
  fail "NR-1: post-check pre-cd symlink swap was not refused (rc $nr1_rc): $nr1_out"
fi
if [[ -z "$CHOWN_CALL" ]]; then
  pass 'NR-1: post-cd refusal runs no chown'
else
  fail "NR-1: post-cd refusal ran chown: $CHOWN_CALL"
fi
if [[ "$(command stat -c %a "$nr1_decoy")" == 700 ]]; then
  pass 'NR-1: decoy directory keeps its mode when pre-cd symlink swap is refused'
else
  fail "NR-1: decoy directory mode changed to $(command stat -c %a "$nr1_decoy")"
fi
if [[ "$PWD" == "$nr1_saved_pwd" ]]; then
  pass 'NR-1: post-cd refusal restores caller PWD'
else
  fail "NR-1: post-cd refusal leaked PWD: $PWD != $nr1_saved_pwd"
fi
command rm -rf -- "$fixture/home/lunarwing/kimi-workspace" "$nr1_decoy"
# Also pin the post-cd owner re-check (`stat -c %u .`) on its own when the
# physical path still matches `$workspace_dir` (an in-place swap to a
# foreign-owned plain directory between the pre-cd check and `cd`).
stat() {
  if [[ "${3:-}" == "." ]]; then
    printf '10001\n'
    return 0
  fi
  command stat "$@"
}
CHOWN_CALL=''
nr1_rc=0
nr1_out="$(prepare_worker_workspace root kimi 2>&1)" || nr1_rc=$?
unset -f stat
if [[ "$nr1_rc" -eq 1 && "$nr1_out" == *'redirected or changed owner on enter'* && -z "$CHOWN_CALL" ]]; then
  pass 'NR-1: post-cd foreign-owner swap at same physical path is refused without chown'
else
  fail "NR-1: post-cd foreign-owner swap was not refused (rc $nr1_rc, chown='$CHOWN_CALL'): $nr1_out"
fi
command rm -rf -- "$fixture/home/lunarwing/kimi-workspace"
unset nr1_decoy nr1_saved_pwd nr1_rc nr1_out

# NO-4 (run-203 review of !1880): the pins above cannot see the rootful
# defects because their tenant IS the invoking account, `sudo` runs fixture
# commands directly and `chown` is a shell no-op — ownership never changes,
# so the tenant chmod always succeeds. This block uses a REAL non-root
# fixture tenant (nobody, 65534), the real `chown`, and a `sudo` that
# actually drops uid, then pins the two rootful contracts:
#   NO-2 — calls 1 and 2 both return 0 and leave the leaf at the container
#          uid with mode 2770. On the !1880 head call 1 fails with
#          `chmod ... Operation not permitted` (tenant_chmod after the
#          container-uid chown), so this pin fails there on call 1.
#   NO-3 — a foreign-owned leaf renamed into the slot (another lane's
#          workspace, 10001) is refused with its ownership untouched.
# Needs euid 0 (CI runs as root; the dev VM reproduces it inside
# `podman unshare`, where `id` also reports uid 0) plus a real chown and a
# real uid switch; otherwise it self-skips with a named reason, like the
# NB-8/ND-2 noexec guards.
no4_sudo() {
  local user="${2:-}"
  [[ "${1:-}" == -u && -n "$user" ]] || return 1
  shift 2
  if [[ "$(id -un)" == "$user" ]]; then
    "$@"
    return
  fi
  if command -v setpriv >/dev/null 2>&1; then
    setpriv --reuid="$(id -u "$user")" --regid="$(id -g "$user")" \
      --clear-groups -- "$@"
  elif command -v runuser >/dev/null 2>&1; then
    runuser -u "$user" -- "$@"
  else
    return 1
  fi
}
no4_ready=no
if [[ "$EUID" == 0 ]] && id -u nobody >/dev/null 2>&1 \
    && no4_sudo -u nobody true >/dev/null 2>&1; then
  no4_probe_dir="$(mktemp -d)"
  if command chown 10001:10001 "$no4_probe_dir" >/dev/null 2>&1 \
      && [[ "$(command stat -c %u "$no4_probe_dir")" == 10001 ]]; then
    no4_ready=yes
  fi
  command rm -rf -- "$no4_probe_dir"
  unset no4_probe_dir
fi
if [[ "$no4_ready" != yes ]]; then
  pass 'NO-2/NO-3 rootful real-chown pins SKIPPED — needs euid 0, a mapped uid 10001 and a real uid switch (dev VM: run under `podman unshare`); environment artifact, not a code verdict'
else
  no4_root="$fixture/no4-home"
  command mkdir -p "$no4_root/lunarwing"
  command chmod 755 "$fixture" "$no4_root" "$no4_root/lunarwing"
  command chown nobody:nogroup "$no4_root/lunarwing" 2>/dev/null \
    || command chown nobody "$no4_root/lunarwing"
  no4_orig_sudo="$(declare -f sudo)"
  no4_orig_lwroot="$(declare -f tenant_lw_root)"
  tenant_lw_root() { printf '%s/lunarwing\n' "$fixture/no4-home"; }
  sudo() { no4_sudo "$@"; }
  unset -f chown  # the mock above is a no-op; this block needs the binary
  # shellcheck disable=SC2034  # read by the sourced prepare_worker_workspace
  MT_ROOTLESS=false
  no4_rc1=0
  no4_rc2=0
  prepare_worker_workspace nobody kimi >/dev/null 2>&1 || no4_rc1=$?
  prepare_worker_workspace nobody kimi >/dev/null 2>&1 || no4_rc2=$?
  if [[ "$no4_rc1" -eq 0 ]]; then
    pass 'NO-2: first rootful prep with a non-root tenant succeeds'
  else
    fail "NO-2: first rootful prep failed (rc $no4_rc1) — tenant chmod after the container-uid chown"
  fi
  if [[ "$no4_rc2" -eq 0 ]]; then
    pass 'NO-2: second rootful prep is idempotent across the container-uid leaf'
  else
    fail "NO-2: second rootful prep refused the container-uid leaf (rc $no4_rc2)"
  fi
  if [[ "$(command stat -c %u "$no4_root/lunarwing/kimi-workspace" 2>/dev/null)" == 10002 ]]; then
    pass 'NO-2: rootful leaf is handed to the container uid'
  else
    fail "NO-2: rootful leaf owner wrong: $(command stat -c %u "$no4_root/lunarwing/kimi-workspace" 2>/dev/null)"
  fi
  if [[ "$(command stat -c %a "$no4_root/lunarwing/kimi-workspace" 2>/dev/null)" == 2770 ]]; then
    pass 'NO-2: rootful leaf mode is 2770'
  else
    fail "NO-2: rootful leaf mode wrong: $(command stat -c %a "$no4_root/lunarwing/kimi-workspace" 2>/dev/null)"
  fi
  # NO-3: the tenant renames another lane's workspace (10001-owned) into
  # this lane's slot; root must refuse before any chown, leaving it 10001.
  no4_slot="$no4_root/lunarwing/slot-10001"
  command mkdir -p "$no4_slot"
  printf 'foreign\n' >"$no4_slot/f.txt"
  command chown -R 10001:10001 "$no4_slot"
  command rm -rf -- "$no4_root/lunarwing/kimi-workspace"
  no4_sudo -u nobody mv "$no4_slot" "$no4_root/lunarwing/kimi-workspace"
  no4_rc3=0
  no4_out3="$(prepare_worker_workspace nobody kimi 2>&1)" || no4_rc3=$?
  if [[ "$no4_rc3" -eq 1 && "$no4_out3" == *'not owned like the tenant root'* ]]; then
    pass 'NO-3: a foreign-owned leaf renamed into the slot is refused'
  else
    fail "NO-3: foreign-owned leaf not refused (rc $no4_rc3): $no4_out3"
  fi
  if [[ "$(command stat -c %u "$no4_root/lunarwing/kimi-workspace" 2>/dev/null)" == 10001 ]]; then
    pass 'NO-3: the refused foreign leaf keeps its ownership'
  else
    fail "NO-3: refused foreign leaf was chowned to $(command stat -c %u "$no4_root/lunarwing/kimi-workspace" 2>/dev/null)"
  fi
  # NR-1 (run-206 review): tenant swaps the leaf in the window between the
  # pre-cd checks and `cd` — (a) to a symlink targeting a root-owned decoy
  # outside the tenant tree (pins `pwd -P`), and (b) in-place to a 10001-
  # owned plain directory at the exact workspace path (pins `stat -c %u .`
  # after `cd` when `pwd -P` still matches).
  no4_decoy="$fixture/no4-decoy"
  command mkdir -p "$no4_decoy"
  printf 'root-secret\n' >"$no4_decoy/secret.txt"
  command chown -R 0:0 "$no4_decoy"
  command chmod 755 "$no4_decoy"
  command rm -rf -- "$no4_root/lunarwing/kimi-workspace"
  stat() {
    command stat "$@"
    if [[ "${3:-}" == "$no4_root/lunarwing" ]]; then
      no4_sudo -u nobody rm -rf -- "$no4_root/lunarwing/kimi-workspace"
      no4_sudo -u nobody ln -s "$no4_decoy" "$no4_root/lunarwing/kimi-workspace"
    fi
  }
  no4_rc4=0
  no4_out4="$(prepare_worker_workspace nobody kimi 2>&1)" || no4_rc4=$?
  unset -f stat
  if [[ "$no4_rc4" -eq 1 && "$no4_out4" == *'redirected or changed owner on enter'* ]]; then
    pass 'NR-1 (rootful): tenant symlink swap before cd is refused'
  else
    fail "NR-1 (rootful): tenant symlink swap before cd was not refused (rc $no4_rc4): $no4_out4"
  fi
  if [[ "$(command stat -c '%u:%a' "$no4_decoy")" == "0:755" \
      && "$(command stat -c %u "$no4_decoy/secret.txt")" == 0 ]]; then
    pass 'NR-1 (rootful): root-owned decoy keeps owner 0 and mode 755'
  else
    fail "NR-1 (rootful): decoy altered: dir=$(command stat -c '%u:%a' "$no4_decoy") file=$(command stat -c %u "$no4_decoy/secret.txt")"
  fi
  no4_swap_foreign="$no4_root/lunarwing/swap-10001"
  command mkdir -p "$no4_swap_foreign"
  command chown 10001:10001 "$no4_swap_foreign"
  command chmod 700 "$no4_swap_foreign"
  command rm -rf -- "$no4_root/lunarwing/kimi-workspace"
  stat() {
    command stat "$@"
    if [[ "${3:-}" == "$no4_root/lunarwing" ]]; then
      no4_sudo -u nobody rm -rf -- "$no4_root/lunarwing/kimi-workspace"
      no4_sudo -u nobody mv "$no4_swap_foreign" "$no4_root/lunarwing/kimi-workspace"
    fi
  }
  no4_rc5=0
  no4_out5="$(prepare_worker_workspace nobody kimi 2>&1)" || no4_rc5=$?
  unset -f stat
  if [[ "$no4_rc5" -eq 1 && "$no4_out5" == *'redirected or changed owner on enter'* \
      && "$(command stat -c '%u:%a' "$no4_root/lunarwing/kimi-workspace")" == "10001:700" ]]; then
    pass 'NR-1 (rootful): in-place foreign-dir swap before cd is refused with owner/mode intact'
  else
    fail "NR-1 (rootful): in-place foreign-dir swap not refused (rc $no4_rc5, $(command stat -c '%u:%a' "$no4_root/lunarwing/kimi-workspace" 2>/dev/null)): $no4_out5"
  fi
  command rm -rf -- "$no4_root" "$no4_decoy"
  eval "$no4_orig_sudo"
  eval "$no4_orig_lwroot"
  unset no4_orig_sudo no4_orig_lwroot no4_slot no4_decoy no4_swap_foreign no4_rc1 no4_rc2 no4_rc3 no4_rc4 no4_rc5 no4_out3 no4_out4 no4_out5
  chown() { CHOWN_CALL="$*"; }
  unset no4_root
fi
unset -f no4_sudo
unset no4_ready

# MI-3 (run-186 review): a tenant-planted hard link inside the workspace
# must keep its original owner — the chown walk skips regular files with a
# link count above 1 so `chown -R` cannot hand an outside file to the
# container uid. MY-1 (run-193 review): the batched `find -exec chown` runs
# the chown BINARY, not the shell-function mock above, so asserting on
# CHOWN_CALL proves nothing about the walk. Put a stub `chown` executable
# first on PATH that logs every invocation, then assert the hard link is
# absent from the log and a plain file is present. Dropping the
# `! ( -type f -links +1 )` clause from the production find reintroduces the
# hard link into the log and fails this pin (mutation-verified).
mi3_outside="$fixture/home/mi3-outside"
mi3_outside_file="$mi3_outside/secret.txt"
command mkdir -p "$mi3_outside"
printf 'root-data' >"$mi3_outside_file"
command rm -rf -- "$fixture/home/lunarwing/kimi-workspace"
command mkdir -p "$fixture/home/lunarwing/kimi-workspace"
command ln "$mi3_outside_file" "$fixture/home/lunarwing/kimi-workspace/link.txt"
printf 'plain' >"$fixture/home/lunarwing/kimi-workspace/plain.txt"
mi3_stub_bin="$fixture/mi3-stub-bin"
mi3_chown_log="$fixture/mi3-chown.log"
command mkdir -p "$mi3_stub_bin"
: >"$mi3_chown_log"
printf '#!/usr/bin/env bash\nprintf "%%s\\n" "$*" >> "%s"\nexit 0\n' "$mi3_chown_log" \
  >"$mi3_stub_bin/chown"
command chmod +x "$mi3_stub_bin/chown"
# NB-8 (run-195 review): a stub that cannot EXECUTE decides the test's
# verdict by accident — on a noexec /tmp the `find -exec` falls through to
# the REAL chown and the walk assertions grade the environment, not the
# code (the dev-VM "MI-3 failure" was exactly this artifact). Verify the
# stub actually runs before trusting the pins below; skip the stub-derived
# assertions with a named reason when the fixture tempdir is noexec.
# ND-2 (run-197 review): the skip must gate EVERY stub-derived assertion
# (MI-3 walk pins AND both WI#461 blocks), not just emit one pass line.
"$mi3_stub_bin/chown" __nb8-probe__ 2>/dev/null || :
if grep -Fq '__nb8-probe__' "$mi3_chown_log"; then
  mi3_stub_exec=yes
else
  mi3_stub_exec=no
fi
# Two chown channels: the top-dir `chown ... .` resolves to the shell-
# function mock above (functions shadow PATH), while `find -exec chown`
# execs the binary, which hits the PATH stub and is logged.
CHOWN_CALL=''
mi3_status=0
if [[ "$mi3_stub_exec" == yes ]]; then
  PATH="$mi3_stub_bin:$PATH" prepare_worker_workspace root kimi >/dev/null 2>&1 || mi3_status=$?
fi
if [[ "$mi3_status" -ne 0 ]]; then
  fail "MI-3: prepare_worker_workspace failed (rc $mi3_status)"
fi
if [[ "$mi3_stub_exec" != yes ]]; then
  pass 'MI-3: top-dir chown pin SKIPPED — fixture tempdir cannot execute stubs (noexec mount; NB-8/ND-2); environment artifact, not a code verdict'
elif [[ "$CHOWN_CALL" == "--no-dereference 10002:10002 ." ]]; then
  pass 'MI-3: top-dir chown uses dot (not -R)'
else
  fail "MI-3: top-dir chown missing or not dot-scoped: $CHOWN_CALL"
fi
if [[ "$mi3_stub_exec" != yes ]]; then
  pass 'MI-3: walk pins SKIPPED — fixture tempdir cannot execute stubs (noexec mount; NB-8/ND-2); environment artifact, not a code verdict'
elif grep -q 'plain.txt' "$mi3_chown_log"; then
  pass 'MI-3: chown walk covers plain files in the workspace'
else
  fail "MI-3: chown walk skipped plain file: $(cat "$mi3_chown_log")"
fi
if [[ "$mi3_stub_exec" != yes ]]; then
  :
elif grep -q 'link.txt' "$mi3_chown_log"; then
  fail 'MI-3: hard link in workspace was chowned (must skip link count > 1)'
else
  pass 'MI-3: hard link in workspace keeps its owner (chown skips link count > 1)'
fi
command rm -f -- "$fixture/home/lunarwing/kimi-workspace/link.txt"
command rm -f -- "$fixture/home/lunarwing/kimi-workspace/plain.txt"
command rm -rf -- "$mi3_outside" "$mi3_stub_bin" "$mi3_chown_log"
unset mi3_outside mi3_outside_file mi3_stub_bin mi3_chown_log mi3_status

# WI#461: a chown failure inside the rootful workspace walk must be a clean
# rc-1 refusal from prepare_worker_workspace — never a bare-command outcome:
# in a direct call a bare chown aborts the whole script from inside the
# function (harness dies, no PASS line, rc != 1), and in a suppressed-errexit
# call context (cmd || status=$?, the shape used here and by the daemon-facing
# callers) the same failure is silently swallowed and the function "succeeds"
# with the ownership never handed over — the reviewer's noexec reproduction
# (NB-8, run-195) confirmed the suppressed-errexit silent swallow shape as a
# real hazard, though the dev-VM MI-3 occurrence itself was later attributed
# to the noexec environment, not production code (see the WI#461 block's
# self-skip guard above).
wi461_stub_bin="$fixture/wi461-stub-bin"
command mkdir -p "$wi461_stub_bin"
printf '#!/usr/bin/env bash\nexit 1\n' >"$wi461_stub_bin/chown"
command chmod +x "$wi461_stub_bin/chown"
command mkdir -p "$fixture/home/lunarwing/kimi-workspace"
wi461_save_pwd="$PWD"
wi461_status=0
# Neutralise the function mock for this block only (see comment above) and
# restore it right after, so the later CHOWN_CALL pins keep their mock.
unset -f chown
PATH="$wi461_stub_bin:$PATH" prepare_worker_workspace root kimi >/dev/null 2>&1 || wi461_status=$?
chown() { CHOWN_CALL="$*"; }
if [[ "$mi3_stub_exec" != yes ]]; then
  pass 'WI#461: chown-failure pins SKIPPED — fixture tempdir cannot execute stubs (noexec mount; NB-8/ND-2); environment artifact, not a code verdict'
elif [[ "$wi461_status" -eq 1 ]]; then
  pass 'WI#461: chown failure refuses cleanly (rc 1, not a set -e abort)'
else
  fail "WI#461: chown failure rc=$wi461_status (expected clean rc 1 refusal)"
fi
if [[ "$mi3_stub_exec" != yes ]]; then
  :
elif [[ "$PWD" == "$wi461_save_pwd" ]]; then
  pass 'WI#461: refusal restores the caller working directory'
else
  fail "WI#461: caller PWD leaked after refusal: $PWD"
fi
command rm -rf -- "$wi461_stub_bin"
unset wi461_stub_bin wi461_save_pwd wi461_status

# WI#461 (NB-9, run-195 review): the walk guard needs its own pin. The block
# above stubs chown to fail on EVERY call, so the function refuses at the
# FIRST guard (the top-dir chown) and the `find -exec` walk's guard never
# runs — removing only the walk guard left the suite green. This case stubs
# chown to SUCCEED for the top-level `.` call (args ending in " .") and FAIL
# for the walk's per-entry calls, then asserts the walk refusal: clean rc 1
# plus the "workspace contents" message naming the second guard. Mutation:
# removing the walk's `if !` guard fails this pin (the function returns 0
# and the message never prints).
wi461b_stub_bin="$fixture/wi461b-stub-bin"
command mkdir -p "$wi461b_stub_bin"
cat >"$wi461b_stub_bin/chown" <<EOF
#!/usr/bin/env bash
for arg in "\$@"; do
  if [[ "\$arg" == "." ]]; then
    exit 0
  fi
done
exit 1
EOF
command chmod +x "$wi461b_stub_bin/chown"
# Populate the workspace BEFORE running: with an empty directory `find .
# -exec chown` never invokes chown at all (find exits 0 with no work), the
# walk guard is trivially satisfied, and the pin cannot fire. A plain file
# in the workspace forces the walk to call the per-entry chown (which is
# exactly what MI-3 pins — the empty-workspace shortcut is not the real
# production shape; tenant workspaces have content).
command mkdir -p "$fixture/home/lunarwing/kimi-workspace"
printf 'nb9\n' >"$fixture/home/lunarwing/kimi-workspace/plaintest.bin"
wi461b_save_pwd="$PWD"
wi461b_status=0
wi461b_out=""
unset -f chown
wi461b_out="$(PATH="$wi461b_stub_bin:$PATH" prepare_worker_workspace root kimi 2>&1)" || wi461b_status=$?
chown() { CHOWN_CALL="$*"; }
if [[ "$mi3_stub_exec" != yes ]]; then
  pass 'WI#461: walk-guard pins SKIPPED — fixture tempdir cannot execute stubs (noexec mount; NB-8/ND-2); environment artifact, not a code verdict'
elif [[ "$wi461b_status" -eq 1 ]]; then
  pass 'WI#461: walk chown failure refuses cleanly (rc 1 from the SECOND guard, not a set -e abort)'
else
  fail "WI#461: walk chown failure rc=$wi461b_status (expected clean rc 1 refusal from the walk guard)"
fi
if [[ "$mi3_stub_exec" != yes ]]; then
  :
elif [[ "$wi461b_out" == *"cannot chown kimi workspace contents"* ]]; then
  pass 'WI#461: walk refusal reports the workspace-contents guard (NB-9)'
else
  fail "WI#461: walk refusal message missing/ambiguous: $wi461b_out"
fi
if [[ "$mi3_stub_exec" != yes ]]; then
  :
elif [[ "$PWD" == "$wi461b_save_pwd" ]]; then
  pass 'WI#461: walk refusal restores the caller working directory'
else
  fail "WI#461: caller PWD leaked after walk refusal: $PWD"
fi
command rm -rf -- "$wi461b_stub_bin"
command rm -f -- "$fixture/home/lunarwing/kimi-workspace/plaintest.bin"
unset wi461b_stub_bin wi461b_save_pwd wi461b_status wi461b_out mi3_stub_exec

cat >"$fixture/env/legacy.env" <<'EOF'
KIMI_API_KEY='key\\with\'quote'
EOF
if [[ "$(_read_env_value "$fixture/env/legacy.env" KIMI_API_KEY)" == "key\with'quote" ]]; then
  pass 'legacy quoted onboarding value is decoded'
else
  fail 'legacy quoted onboarding value was not decoded'
fi
cat >"$fixture/env/current.env" <<'EOF'
KIMI_API_KEY="key'with\\slashes"
EOF
if [[ "$(_read_env_value "$fixture/env/current.env" KIMI_API_KEY)" == "key'with\slashes" ]]; then
  pass 'systemd-safe quoted value is decoded'
else
  fail 'systemd-safe quoted value was not decoded'
fi

mkdir -p "$fixture/target/kimicode4lunarwing"
# Override consumed by sourced worker builder.
# shellcheck disable=SC2034
CONTAINER_RT=docker
ensure_container_runtime() { :; }
# Accumulate every runtime call: the builder now builds to a candidate tag and
# promotes with a trailing tag/rmi pair, so the last call alone would hide the
# build invocation the assertions below check.
docker() { BUILD_CALL+="
$*"; }
BUILD_CALL=''
# Function comes from sourced mt-admin later in ShellCheck's composed parse.
# shellcheck disable=SC2218
LUNARWING_ROOT="$fixture/target" build_kimi_worker false true 9.9.9 "$fixture/target" >/dev/null
if [[ "$BUILD_CALL" == *'
build '* || "$BUILD_CALL" == 'build'* ]] \
  && [[ "$BUILD_CALL" == *'--build-arg WITH_TOOLCHAINS=true'* ]] \
  && [[ "$BUILD_CALL" == *'--build-arg KIMI_CODE_VERSION=9.9.9'* ]] \
  && [[ "$BUILD_CALL" == *"$fixture/target/kimicode4lunarwing"* ]]; then
  pass 'Kimi builder forwards profile/version against requested source root'
else
  fail "Kimi builder contract wrong: $BUILD_CALL"
fi

require_root() { :; }
BUILD_CALL=''
build_tenant() { BUILD_CALL="tenant:$*"; }
main build-tenant root --with-kimi --with-toolchains
if [[ "$BUILD_CALL" == 'tenant:root false false false true true false false false' ]]; then
  pass 'build-tenant forwards Kimi toolchain flag'
else
  fail "build-tenant forwarding wrong: $BUILD_CALL"
fi

build_all() { BUILD_CALL="all:$*"; }
main build-all --with-kimi --with-toolchains
if [[ "$BUILD_CALL" == 'all:false false false true true false false' ]]; then
  pass 'build-all forwards Kimi toolchain flag'
else
  fail "build-all forwarding wrong: $BUILD_CALL"
fi

build_kimi_worker() { BUILD_CALL="kimi:$*"; }
main build-kimi-worker --with-toolchains --kimi-code-version 9.9.9
if [[ "$BUILD_CALL" == 'kimi:false true 9.9.9' ]]; then
  pass 'build-kimi-worker forwards toolchain and version flags'
else
  fail "build-kimi-worker forwarding wrong: $BUILD_CALL"
fi

printf 'file-only-secret\n' >"$fixture/kimi-api-key"
chmod 600 "$fixture/kimi-api-key"
CAPTURED_KIMI_KEY=''
add_tenant() { CAPTURED_KIMI_KEY="${22:-}"; }
with_tenant_lifecycle_lock() { shift; "$@"; }
# WI#330: add-tenant refuses to run with no LLM endpoint at all, so the
# api-key-file lane passes an explicit one.
main add-tenant root --kimi-api-key-file "$fixture/kimi-api-key" --tensorzero-url http://tz:3030
if [[ "$CAPTURED_KIMI_KEY" == 'file-only-secret' ]]; then
  pass 'add-tenant reads Kimi API key from file'
else
  fail 'add-tenant did not read Kimi API key from file'
fi

# These builder contracts live in mt-admin-lib/05-tenant-build.sh after the
# mt-admin library split (the root dispatcher sources the library). Derive the
# path from MT_ADMIN, not SCRIPT_DIR: sourcing "$MT_ADMIN" overwrites
# SCRIPT_DIR with ic/scripts/.
BUILD_LIB="$(dirname "$MT_ADMIN")/mt-admin-lib/05-tenant-build.sh"
assert_contains "$BUILD_LIB" 'local source_root="${4:-$LUNARWING_ROOT}"' 'Kimi builder accepts source-root contract'
assert_contains "$BUILD_LIB" '"$(tenant_lw_root "$name")"' 'tenant build passes tenant checkout to Kimi builder'
assert_contains "$BUILD_LIB" 'local source_root="${3:-$LUNARWING_ROOT}"' 'OpenCode builder accepts source-root contract'
assert_contains "$BUILD_LIB" 'build_opencode_worker "false" "$with_toolchains" "$(tenant_lw_root "$name")"' 'tenant build passes tenant checkout to OpenCode builder'
assert_contains "$BUILD_LIB" 'build-all refuses dirty worker source in tenant checkout' 'build-all rejects mismatched dirty worker trees'
KIMI_DOCKERFILE="$LUNARWING_ROOT/kimicode4lunarwing/Dockerfile"
# Pin consistency, version-agnostic: the Dockerfile build-arg default, the CI
# build script, and the committed npm lock must all agree. Deriving the
# expected value instead of hard-coding it means a future version bump cannot
# silently desync one surface from the others (it did: 0.43.1 -> 2.0.2 left
# this assertion behind and red-lit the shell-harnesses job).
KIMI_PKG_VERSION="$(python3 -c "import json,sys; print(json.load(open('$LUNARWING_ROOT/kimicode4lunarwing/kimi-cli/package.json'))['dependencies']['@moonshot-ai/kimi-code'])" 2>/dev/null)"
if [[ -n "$KIMI_PKG_VERSION" ]]; then
  pass "Kimi CLI version is discoverable from package.json ($KIMI_PKG_VERSION)"
else
  fail 'Kimi CLI version could not be read from package.json'
fi
assert_contains "$KIMI_DOCKERFILE" "ARG KIMI_CODE_VERSION=$KIMI_PKG_VERSION" \
  'Kimi image build-arg default matches the committed CLI lock'
# WI#1159: the lane's source_ref is the commit the published tarball was built
# from, not the npm version, so it is checked against KIMI_SOURCE_REF.
# WI#1190 corrected this comment: it used to claim that the version-to-commit
# tie was enforced by .gitlab/scripts/validate_config.py. It was not — that
# script only checked the Dockerfile default against the build script's build
# arg and the 40-hex shape, so a version bump that forgot the pin, or a pin
# naming another project's commit, passed every gate. The tie is now real:
# validate_config.py binds KIMI_SOURCE_REF to KIMI_CODE_VERSION through the
# committed kimi-cli/source-ref.json map, and the in-image gate
# kimi-cli/verify-source-ref.mjs enforces the same pair during the build.
KIMI_SOURCE_REF="$(sed -n 's/^ARG KIMI_SOURCE_REF=\([0-9a-f]\{40\}\)$/\1/p' "$KIMI_DOCKERFILE" | head -1)"
if [[ -n "$KIMI_SOURCE_REF" ]]; then
  pass "Kimi source commit pin is discoverable from the Dockerfile ($KIMI_SOURCE_REF)"
else
  fail 'Kimi Dockerfile carries no 40-hex KIMI_SOURCE_REF commit pin'
fi
assert_contains "$LUNARWING_ROOT/.gitlab/scripts/build-worker-image.sh" "source_ref=$KIMI_SOURCE_REF" \
  'Kimi worker publication source_ref matches the Dockerfile commit pin'
assert_contains "$LUNARWING_ROOT/.gitlab/scripts/build-worker-image.sh" "KIMI_CODE_VERSION=$KIMI_PKG_VERSION" \
  'Kimi worker build args carry the committed CLI lock version'
assert_contains "$LUNARWING_ROOT/.gitlab/scripts/build-worker-image.sh" "KIMI_SOURCE_REF=$KIMI_SOURCE_REF" \
  'Kimi worker build args carry the Dockerfile commit pin'
# WI#1190: the pin must be tied to the version, not merely well-shaped. The
# reviewed map records which commit each version was published from.
KIMI_MAP="$LUNARWING_ROOT/kimicode4lunarwing/kimi-cli/source-ref.json"
KIMI_MAP_REF="$(python3 -c "import json,sys; print(json.load(open('$KIMI_MAP'))['releases'].get('$KIMI_PKG_VERSION',{}).get('source_ref',''))" 2>/dev/null)"
if [[ -n "$KIMI_MAP_REF" ]]; then
  pass "Kimi source-ref map records a commit for $KIMI_PKG_VERSION ($KIMI_MAP_REF)"
else
  fail "Kimi source-ref map has no reviewed entry for $KIMI_PKG_VERSION"
fi
if [[ "$KIMI_MAP_REF" == "$KIMI_SOURCE_REF" ]]; then
  pass 'Kimi Dockerfile commit pin matches the reviewed source-ref map entry'
else
  fail "Kimi commit pin $KIMI_SOURCE_REF differs from the reviewed map entry $KIMI_MAP_REF"
fi
# WI#1190: a global ARG declared before the first FROM is invisible to a stage
# that does not re-declare it, so the pin reached no RUN and the built image
# carried no trace of it.
KIMI_STAGE_DECLS="$(grep -c '^ARG KIMI_SOURCE_REF$' "$KIMI_DOCKERFILE" || true)"
if [[ "$KIMI_STAGE_DECLS" -ge 2 ]]; then
  pass "Kimi image re-declares ARG KIMI_SOURCE_REF in both stages ($KIMI_STAGE_DECLS)"
else
  fail "Kimi image re-declares ARG KIMI_SOURCE_REF in $KIMI_STAGE_DECLS stages, expected 2"
fi
assert_contains "$KIMI_DOCKERFILE" 'org.opencontainers.image.kimi-source-ref="${KIMI_SOURCE_REF}"' \
  'Kimi image records the upstream commit in its labels'
assert_contains "$KIMI_DOCKERFILE" 'node /opt/kimi-cli/verify-source-ref.mjs /opt/kimi-cli' \
  'Kimi image gates the build on the reviewed source-ref map'
assert_contains "$LUNARWING_ROOT/.gitlab/scripts/build-worker-image.sh" 'kimicode4lunarwing/kimi-cli/source-ref.json' \
  'Kimi worker-inputs manifest hashes the reviewed source-ref map'
assert_contains "$LUNARWING_ROOT/.gitlab/scripts/build-worker-image.sh" 'kimicode4lunarwing/kimi-cli/verify-source-ref.mjs' \
  'Kimi worker-inputs manifest hashes the source-ref gate'
# The tenant build path passes KIMI_CODE_VERSION as a build-arg override rather
# than carrying a default, so assert the flag plumbing, not a literal version.
assert_contains "$BUILD_LIB" '--build-arg KIMI_CODE_VERSION="${kimi_code_version}"' \
  'Kimi tenant builder forwards the version build-arg'
assert_contains "$KIMI_DOCKERFILE" 'COPY kimi-cli/package.json kimi-cli/package-lock.json kimi-cli/source-ref.json kimi-cli/verify-source-ref.mjs /opt/kimi-cli/' 'Kimi image copies the reviewed CLI lock, source-ref map and gate'
assert_contains "$KIMI_DOCKERFILE" 'npm ci --omit=dev --prefix /opt/kimi-cli' 'Kimi image installs selected package from its lock'
assert_contains "$KIMI_DOCKERFILE" 'org.opencontainers.image.toolchain-profile="${WITH_TOOLCHAINS}"' 'Kimi image records toolchain profile'
assert_contains "$KIMI_DOCKERFILE" 'libz-dev' 'Kimi toolchain packages match OpenCode zlib development support'

# WI#454/ME-1: since WI#400 the container runs as root, so the image-wide PATH
# must carry only root-owned directories — a task-owned entry first would let
# the task uid plant a file that root executes (the HEALTHCHECK resolves
# through this PATH, and so does the root entrypoint and the bridge's setpriv
# lookup). Pin that no /home/<lane> entry survives in the image PATH, and that
# the healthcheck's curl is the absolute /usr/bin one.
KIMI_IMAGE_PATH_LINE="$(sed -n 's/^ *PATH=\(.*\)$/\1/p' "$KIMI_DOCKERFILE" | tail -1)"
if [[ "$KIMI_IMAGE_PATH_LINE" != *"/home/kimi"* && "$KIMI_IMAGE_PATH_LINE" != *"/home/opencode"* ]]; then
  pass 'Kimi image PATH carries no task-owned directories (WI#454/ME-1)'
else
  fail "Kimi image PATH carries a task-owned directory: $KIMI_IMAGE_PATH_LINE"
fi
assert_contains "$KIMI_DOCKERFILE" 'CMD /usr/bin/curl -sf http://127.0.0.1:8443/ready' \
  'Kimi healthcheck pins the absolute curl (WI#454/ME-1)'
KIMI_ENTRYPOINT="$LUNARWING_ROOT/kimicode4lunarwing/entrypoint.sh"
assert_contains "$KIMI_ENTRYPOINT" \
  'export PATH=/usr/local/cargo/bin:/usr/local/go/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin' \
  'Kimi entrypoint pins the root-owned PATH before its first command (WI#454/ME-1)'
assert_contains "$KIMI_ENTRYPOINT" \
  'TASK_PATH="/home/kimi/.cargo/bin:/usr/local/cargo/bin:/usr/local/go/bin:/home/kimi/go/bin:$PATH"' \
  'Kimi entrypoint hands the task toolchain over at the drop (WI#454/ME-1)'
OPENCODE_DOCKERFILE="$LUNARWING_ROOT/opencode4lunarwing/Dockerfile"
OC_IMAGE_PATH_LINE="$(sed -n 's/^ *PATH=\(.*\)$/\1/p' "$OPENCODE_DOCKERFILE" | tail -1)"
if [[ "$OC_IMAGE_PATH_LINE" != *"/home/opencode"* && "$OC_IMAGE_PATH_LINE" != *"/home/kimi"* ]]; then
  pass 'OpenCode image PATH carries no task-owned directories (WI#454/ME-1)'
else
  fail "OpenCode image PATH carries a task-owned directory: $OC_IMAGE_PATH_LINE"
fi
assert_contains "$OPENCODE_DOCKERFILE" 'CMD /usr/bin/curl -sf http://127.0.0.1:8443/health' \
  'OpenCode healthcheck pins the absolute curl (WI#454/ME-1)'
OPENCODE_ENTRYPOINT="$LUNARWING_ROOT/opencode4lunarwing/entrypoint.sh"
assert_contains "$OPENCODE_ENTRYPOINT" \
  'export PATH=/usr/local/cargo/bin:/usr/local/go/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/bun-node-fallback-bin' \
  'OpenCode entrypoint pins the root-owned PATH before its first command (WI#454/ME-1)'
assert_contains "$OPENCODE_ENTRYPOINT" \
  'TASK_PATH="/home/opencode/.cargo/bin:/usr/local/cargo/bin:/usr/local/go/bin:/home/opencode/go/bin:$PATH"' \
  'OpenCode entrypoint hands the task toolchain over at the drop (WI#454/ME-1)'

help_output="$(usage)"
if [[ "$(grep -c -- '--with-toolchains' <<<"$help_output")" -ge 4 ]]; then
  pass 'help documents toolchains for aggregate and worker builds'
else
  fail 'help omits toolchain support'
fi
if [[ "$help_output" == *'--kimi-api-key <key>'* || "$help_output" == *'--api-key <key>'* ]]; then
  fail 'help still recommends passing Kimi API key through argv'
else
  pass 'help documents file-based Kimi API key input only'
fi
# Worker container argv is assembled in mt-admin-lib/09-worker-config.sh
# (BUILD_LIB above points at 05-tenant-build.sh).
WORKER_LIB="$(dirname "$MT_ADMIN")/mt-admin-lib/09-worker-config.sh"
if grep -Fq 'env_flags+=(-e "KIMI_API_KEY=' "$WORKER_LIB"; then
  fail 'Kimi API key still enters container runtime argv'
else
  pass 'Kimi API key stays out of container runtime argv'
fi

# WI#206: the kimi imperative launch path must not mount the SSH agent socket
# and must set no-new-privileges. Scope the check to the kimi container block:
# from start_tenant_kimi to the next worker section.
KIMI_BLOCK="$(awk '/^start_tenant_kimi\(\)/,/^stop_tenant_kimi\(\)/' "$WORKER_LIB")"
if grep -Fq 'ssh-agent.sock' <<<"$KIMI_BLOCK"; then
  fail 'kimi imperative launch still mounts the SSH agent socket (WI#206)'
else
  pass 'kimi imperative launch has no SSH agent mount (WI#206)'
fi
if grep -Fq -- '--security-opt no-new-privileges' <<<"$KIMI_BLOCK"; then
  pass 'kimi imperative launch sets no-new-privileges (WI#206)'
else
  fail 'kimi imperative launch missing no-new-privileges (WI#206)'
fi
# WI#400 KW-3/LD-7: the root-bridge lanes run the bridge with a trimmed
# capability set instead of the default root set. The FULL string is pinned:
# WI#454: every imperative bridge drops all capabilities and the task launch
# helper carries the read-only SSH mount for non-kimi lanes.
for lane in kimi opencode opencode2 pebble; do
  LANE_BLOCK="$(awk "/^start_tenant_${lane}\\(\\)/,/^stop_tenant_${lane}\\(\\)/" "$WORKER_LIB")"
  if grep -Fq -- '--cap-drop ALL' <<<"$LANE_BLOCK" \
    && ! grep -Fq -- '--cap-add' <<<"$LANE_BLOCK"; then
    pass "$lane imperative bridge runs with no capabilities (WI#454)"
  else
    fail "$lane imperative bridge has the wrong capability contract (WI#454)"
  fi
done
for lane in opencode opencode2 pebble; do
  TASK_BLOCK="$(declare -f prepare_worker_task_launch)"
  if grep -Fq -- '-v "${ssh_agent_dir}:/tmp/ssh-agent:ro,z"' <<<"$TASK_BLOCK" \
    && grep -Fq -- 'SSH_AUTH_SOCK=/tmp/ssh-agent/ssh-agent.sock' <<<"$TASK_BLOCK"; then
    pass "$lane imperative task launch mounts the ssh-agent directory read-only"
  else
    fail "$lane imperative task launch missing the read-only ssh-agent directory mount"
  fi
done
# WI#454: every imperative bridge sets no-new-privileges.
for lane in kimi opencode opencode2 pebble; do
  LANE_BLOCK="$(awk "/^start_tenant_${lane}\\(\\)/,/^stop_tenant_${lane}\\(\\)/" "$WORKER_LIB")"
  if grep -Fq -- '--security-opt no-new-privileges' <<<"$LANE_BLOCK"; then
    pass "$lane imperative bridge sets no-new-privileges (WI#454)"
  else
    fail "$lane imperative bridge missing no-new-privileges (WI#454)"
  fi
done
# The launch contract must carry the policy change so existing containers
# force-recreate instead of surviving with the old mount.
ROOT_SCRIPT="$(dirname "$MT_ADMIN")/lunarwing-mt-admin.sh"
assert_contains "$ROOT_SCRIPT" 'KIMI_ROOTLESS_LAUNCH_CONTRACT="userns=${KIMI_USERNS};no-ssh-agent;no-new-privileges;cap-trim;non-root-split-v1"' \
  'kimi launch contract records the non-root split (WI#454)'
# Contract changes recreate old RW-mount containers on rootless AND rootful
# imperative lanes. Quadlet recreations hash the rendered Volume= line.
assert_contains "$ROOT_SCRIPT" 'OPENCODE_ROOTLESS_LAUNCH_CONTRACT="userns=${OPENCODE_USERNS};ssh-agent-dir-ro;no-new-privileges;cap-trim;non-root-split-v1"' \
  'opencode launch contract records the non-root split (WI#454)'
assert_contains "$ROOT_SCRIPT" 'OPENCODE2_ROOTLESS_LAUNCH_CONTRACT="userns=${OPENCODE2_USERNS};ssh-agent-dir-ro;non-root-split-v1"' \
  'opencode2 launch contract records the non-root split (WI#454)'
assert_contains "$ROOT_SCRIPT" 'PEBBLE_ROOTLESS_LAUNCH_CONTRACT="userns=${PEBBLE_USERNS};ssh-agent-dir-ro;no-new-privileges;cap-trim;non-root-split-v1"' \
  'pebble launch contract records the non-root split (WI#454)'
assert_contains "$WORKER_LIB" 'local opencode_launch_contract="ssh-agent-dir-ro;cap-trim;non-root-split-v1"' \
  'rootful opencode includes the non-root split in its launch contract'
assert_contains "$WORKER_LIB" 'local launch_contract="ssh-agent-dir-ro;non-root-split-v1"' \
  'rootful opencode2 includes the non-root split in its launch contract'

_store_container_hash root old-rootless "$env_file" "userns=${OPENCODE_USERNS};ssh-agent-dir"
if _container_config_changed root old-rootless "$env_file" "$OPENCODE_ROOTLESS_LAUNCH_CONTRACT"; then
  pass 'rootless legacy RW mount triggers recreation'
else
  fail 'rootless legacy RW mount survived config check'
fi
_store_container_hash root old-rootless "$env_file" "$OPENCODE_ROOTLESS_LAUNCH_CONTRACT"
if _container_config_changed root old-rootless "$env_file" "$OPENCODE_ROOTLESS_LAUNCH_CONTRACT"; then
  fail 'rootless read-only mount triggers unnecessary recreation'
else
  pass 'rootless read-only mount has stable config hash'
fi
_store_container_hash root old-rootful "$env_file"
if _container_config_changed root old-rootful "$env_file" 'ssh-agent-dir-ro'; then
  pass 'rootful legacy RW mount triggers recreation'
else
  fail 'rootful legacy RW mount survived config check'
fi
# The baked worker policy (WI#206): guard back on + PreToolUse hook shipped.
KIMI_CONFIG="$LUNARWING_ROOT/kimicode4lunarwing/config/config.toml"
assert_contains "$KIMI_CONFIG" 'dangerous_command_guard = true' \
  'baked kimi config re-enables the dangerous-command guard'
assert_contains "$KIMI_CONFIG" 'headless_command_guard.mjs' \
  'baked kimi config wires the PreToolUse guard hook'
assert_contains "$LUNARWING_ROOT/kimicode4lunarwing/entrypoint.sh" 'unset KIMI_CODE_DANGEROUS_COMMAND_GUARD' \
  'entrypoint scrubs the guard-disable env var'
if [[ -f "$LUNARWING_ROOT/kimicode4lunarwing/hooks/headless_command_guard.mjs" ]]; then
  pass 'headless command guard hook ships with the worker'
else
  fail 'headless command guard hook missing'
fi

if [[ "$failures" -ne 0 ]]; then
  printf 'RESULT: %d failure(s)\n' "$failures"
  exit 1
fi
printf 'RESULT: all Kimi mt-admin tests passed\n'
