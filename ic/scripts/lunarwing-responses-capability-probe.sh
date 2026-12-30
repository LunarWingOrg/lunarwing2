#!/usr/bin/env bash
#
# lunarwing-responses-capability-probe.sh — read-only deployment-side recorder
# for OpenAI Responses API (/v1/responses) capability (WI#1315).
#
# WI#1315 is an INFO item on the TensorMoon compat lane: it documents that the
# advertised "responses support" is a dead stub, because the gateway never
# registers /v1/responses. The route inventory itself is a source fact, but
# what a *deployment* exposes is not: a proxy in front of the gateway may serve
# Responses on its own, or normalize unknown paths. This script records that
# deployment-side observation, per target, without touching ic/src.
#
# It is a RECORDER, not a gate: an unregistered /v1/responses is the expected
# documented state today, so the exit status reports whether the probe ran,
# never whether Responses is present.
#
# Probes are GET-only on purpose. An axum router answers a known path with a
# different method 405 and an unknown path with the 404 fallback, so GET
# discriminates registration without dispatching a handler — no LLM call, no
# token spend, no side effects on the tenant.
#
# A bearer token is only ever read from the environment (LW_PROBE_TOKEN) or
# --token; it is never printed, never written to the record, and never sent
# over plain http to a non-loopback host unless --allow-insecure-token is given.
# Response bodies are reduced to a shape token ("empty" / "openai-error" /
# "other") so no operator- or proxy-controlled bytes reach the record.
#
# Usage:
#   ic/scripts/lunarwing-responses-capability-probe.sh --url <base-url> [options]
#
# Exit status:
#   0  probe completed and a record was emitted
#   1  classifier self-test failed (--self-test)
#   2  usage / safety refusal
#   3  target unreachable (health probe could not connect)
#
# See docs/ops/WI1315_RESPONSES_CAPABILITY_RECORD.md for the record contract
# and the direct-gateway vs proxy attribution rules.

set -euo pipefail

readonly PROG=${0##*/}
readonly DEFAULT_TIMEOUT=10
readonly CONTROL_PATH="/v1/__wi1315_absent_control__"

usage() {
    cat <<'EOF'
Usage:
  lunarwing-responses-capability-probe.sh --url <base-url> [options]

Options:
  --url <base-url>         Gateway or proxy base URL (env: LW_PROBE_URL)
  --label <name>           Record label, e.g. direct-gateway or proxy
                           (env: LW_PROBE_LABEL; default: unlabeled)
  --token <bearer>         Bearer token for protected routes (env: LW_PROBE_TOKEN
                           is preferred — a --token value is visible in ps)
  --note <text>            Free-text attribution note stored in the record
  --timeout <seconds>      Per-probe curl timeout (default: 10)
  --json                   Emit one JSON object instead of key=value lines
  --allow-insecure-token   Permit sending a token over plain http to a
                           non-loopback host
  --self-test              Run the classifier self-test and exit
  -h, --help               Show this help

Run it once per target and keep the two records apart: a proxy that serves
Responses independently is not gateway support.
EOF
}

json_escape() {
    local s=$1
    s=${s//\\/\\\\}
    s=${s//\"/\\\"}
    s=${s//$'\n'/ }
    s=${s//$'\r'/ }
    s=${s//$'\t'/ }
    printf '%s' "$s"
}

# Registration discriminator for a single HTTP status. 401/403 cannot prove a
# route exists: a proxy may enforce auth globally, so it stays inconclusive.
classify_route_state() {
    case "$1" in
        404) printf 'unregistered' ;;
        405) printf 'registered-method-mismatch' ;;
        401 | 403) printf 'auth-blocked-inconclusive' ;;
        2??) printf 'registered' ;;
        000) printf 'unreachable' ;;
        *) printf 'other' ;;
    esac
}

# Combine the /v1/responses status with the absent-path control. A proxy that
# answers an obviously absent path the same way it answers /v1/responses is
# normalizing unknown paths, so only a 404 pair is trustworthy evidence of
# non-registration.
resolve_route_state() {
    local responses_status=$1 control_status=$2
    if [[ $responses_status == 000 || $control_status == 000 ]]; then
        printf 'unreachable'
        return 0
    fi
    if [[ $responses_status == "$control_status" && $responses_status != 404 ]]; then
        printf 'inconclusive-proxy-normalized'
        return 0
    fi
    classify_route_state "$responses_status"
}

classify_body_shape() {
    local body_file=$1
    if [[ ! -s $body_file ]]; then
        printf 'empty'
        return 0
    fi
    if grep -q '"error"' "$body_file" && grep -q '"message"' "$body_file"; then
        printf 'openai-error'
        return 0
    fi
    printf 'other'
}

sanitize_url() {
    local url=$1
    url=${url%%\?*}
    url=${url%%#*}
    local scheme=${url%%://*}
    local rest=${url#*://}
    local authority=${rest%%/*}
    local path=${rest#"$authority"}
    printf '%s://%s%s' "$scheme" "${authority##*@}" "$path"
}

url_host() {
    local url=$1
    local rest=${url#*://}
    local authority=${rest%%/*}
    authority=${authority##*@}
    if [[ $authority == \[*\]* ]]; then
        printf '%s' "${authority%%\]*}]"
        return 0
    fi
    printf '%s' "${authority%%:*}"
}

is_loopback_host() {
    case "$1" in
        localhost | 127.* | ::1 | '[::1]') return 0 ;;
        *) return 1 ;;
    esac
}

extract_json_string() {
    local file=$1 key=$2 value
    value=$(sed -n "s/.*\"${key}\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$file")
    printf '%s' "${value%%$'\n'*}"
}

probe_status() {
    local url=$1 body_file=$2 status
    local -a args=(
        --silent
        --output "$body_file"
        --write-out '%{http_code}'
        --max-time "$timeout"
        --request GET
    )
    if [[ -n $token ]]; then
        args+=(--header "Authorization: Bearer ${token}")
    fi
    status=$(curl "${args[@]}" "$url" 2>/dev/null) || status="000"
    printf '%s' "$status"
}

emit_text_record() {
    printf 'wi=1315\n'
    printf 'probe_label=%s\n' "$label"
    printf 'target_url=%s\n' "$safe_url"
    printf 'tested_at=%s\n' "$tested_at"
    printf 'gateway_version=%s\n' "$gateway_version"
    printf 'health_status=%s\n' "$health_status"
    printf 'models_get_status=%s\n' "$models_status"
    printf 'chat_completions_get_status=%s\n' "$chat_status"
    printf 'responses_get_status=%s\n' "$responses_status"
    printf 'control_get_status=%s\n' "$control_status"
    printf 'responses_route_state=%s\n' "$responses_state"
    printf 'responses_body_shape=%s\n' "$responses_shape"
    printf 'note=%s\n' "$note"
}

emit_json_record() {
    printf '{'
    printf '"wi":1315,'
    printf '"probe_label":"%s",' "$(json_escape "$label")"
    printf '"target_url":"%s",' "$(json_escape "$safe_url")"
    printf '"tested_at":"%s",' "$(json_escape "$tested_at")"
    printf '"gateway_version":"%s",' "$(json_escape "$gateway_version")"
    printf '"health_status":"%s",' "$(json_escape "$health_status")"
    printf '"models_get_status":"%s",' "$(json_escape "$models_status")"
    printf '"chat_completions_get_status":"%s",' "$(json_escape "$chat_status")"
    printf '"responses_get_status":"%s",' "$(json_escape "$responses_status")"
    printf '"control_get_status":"%s",' "$(json_escape "$control_status")"
    printf '"responses_route_state":"%s",' "$(json_escape "$responses_state")"
    printf '"responses_body_shape":"%s",' "$(json_escape "$responses_shape")"
    printf '"note":"%s"' "$(json_escape "$note")"
    printf '}\n'
}

run_self_test() {
    local failures=0 tmp
    local -a cases=(
        "404 unregistered"
        "405 registered-method-mismatch"
        "401 auth-blocked-inconclusive"
        "403 auth-blocked-inconclusive"
        "200 registered"
        "204 registered"
        "000 unreachable"
        "500 other"
    )
    local entry status expected got
    for entry in "${cases[@]}"; do
        status=${entry%% *}
        expected=${entry##* }
        got=$(classify_route_state "$status")
        if [[ $got != "$expected" ]]; then
            printf 'FAIL classify_route_state(%s)=%s expected=%s\n' "$status" "$got" "$expected" >&2
            failures=$((failures + 1))
        fi
    done

    tmp=$(mktemp -d)
    : >"$tmp/empty"
    printf '{"error":{"message":"nope","type":"invalid_request_error"}}' >"$tmp/openai"
    printf 'not json' >"$tmp/other"
    for entry in "empty empty" "openai openai-error" "other other"; do
        got=$(classify_body_shape "$tmp/${entry%% *}")
        expected=${entry##* }
        if [[ $got != "$expected" ]]; then
            printf 'FAIL classify_body_shape(%s)=%s expected=%s\n' "${entry%% *}" "$got" "$expected" >&2
            failures=$((failures + 1))
        fi
    done
    rm -rf "$tmp"

    for entry in \
        "404 404 unregistered" \
        "404 401 unregistered" \
        "405 404 registered-method-mismatch" \
        "200 404 registered" \
        "200 200 inconclusive-proxy-normalized" \
        "401 401 inconclusive-proxy-normalized" \
        "000 000 unreachable" \
        "404 000 unreachable" \
        "000 404 unreachable"; do
        local rs cs
        rs=${entry%% *}
        cs=${entry#* }
        cs=${cs%% *}
        expected=${entry##* }
        got=$(resolve_route_state "$rs" "$cs")
        if [[ $got != "$expected" ]]; then
            printf 'FAIL resolve_route_state(%s,%s)=%s expected=%s\n' "$rs" "$cs" "$got" "$expected" >&2
            failures=$((failures + 1))
        fi
    done

    for entry in \
        "http://user:pw@example.com:8080/base http://example.com:8080/base" \
        "https://example.com/v1?x=1 https://example.com/v1" \
        "http://[::1]:8080 http://[::1]:8080"; do
        got=$(sanitize_url "${entry%% *}")
        expected=${entry#* }
        if [[ $got != "$expected" ]]; then
            printf 'FAIL sanitize_url(%s)=%s expected=%s\n' "${entry%% *}" "$got" "$expected" >&2
            failures=$((failures + 1))
        fi
    done

    for entry in "http://127.0.0.1:8080 127.0.0.1" "https://example.com example.com" \
        "http://[::1]:8080 [::1]" "http://user@host:9/x host"; do
        got=$(url_host "${entry%% *}")
        expected=${entry#* }
        if [[ $got != "$expected" ]]; then
            printf 'FAIL url_host(%s)=%s expected=%s\n' "${entry%% *}" "$got" "$expected" >&2
            failures=$((failures + 1))
        fi
    done

    if [[ $failures -eq 0 ]]; then
        printf 'self-test: ok\n'
        return 0
    fi
    printf 'self-test: %d failure(s)\n' "$failures" >&2
    return 1
}

url=${LW_PROBE_URL:-}
label=${LW_PROBE_LABEL:-unlabeled}
token=${LW_PROBE_TOKEN:-}
note=""
timeout=$DEFAULT_TIMEOUT
json=0
allow_insecure_token=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --url)
            url=${2:-}
            shift 2
            ;;
        --label)
            label=${2:-}
            shift 2
            ;;
        --token)
            token=${2:-}
            shift 2
            ;;
        --note)
            note=${2:-}
            shift 2
            ;;
        --timeout)
            timeout=${2:-}
            shift 2
            ;;
        --json)
            json=1
            shift
            ;;
        --allow-insecure-token)
            allow_insecure_token=1
            shift
            ;;
        --self-test)
            run_self_test
            exit $?
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            printf '%s: unknown argument: %s\n' "$PROG" "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [[ -z $url ]]; then
    printf '%s: --url (or LW_PROBE_URL) is required\n' "$PROG" >&2
    exit 2
fi
if [[ $url != http://* && $url != https://* ]]; then
    printf '%s: --url must be an http:// or https:// base URL\n' "$PROG" >&2
    exit 2
fi
if ! [[ $timeout =~ ^[0-9]+$ ]] || [[ $timeout -eq 0 ]]; then
    printf '%s: --timeout must be a positive integer number of seconds\n' "$PROG" >&2
    exit 2
fi

base=${url%/}
scheme=${base%%://*}
host=$(url_host "$base")
safe_url=$(sanitize_url "$base")

if [[ -n $token && $scheme != https ]]; then
    if ! is_loopback_host "$host" && [[ $allow_insecure_token -ne 1 ]]; then
        printf '%s: refusing to send a bearer token over plain http to non-loopback host %s\n' \
            "$PROG" "$host" >&2
        printf '%s: use https, or pass --allow-insecure-token if this hop is trusted\n' "$PROG" >&2
        exit 2
    fi
fi

workdir=$(mktemp -d)
trap 'rm -rf "$workdir"' EXIT

tested_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)

health_status=$(probe_status "$base/api/health" "$workdir/health")
models_status=$(probe_status "$base/v1/models" "$workdir/models")
chat_status=$(probe_status "$base/v1/chat/completions" "$workdir/chat")
responses_status=$(probe_status "$base/v1/responses" "$workdir/responses")
control_status=$(probe_status "$base$CONTROL_PATH" "$workdir/control")

gateway_version="unavailable-no-token"
if [[ -n $token ]]; then
    status_probe=$(probe_status "$base/api/gateway/status" "$workdir/status")
    if [[ $status_probe == 2?? ]]; then
        gateway_version=$(extract_json_string "$workdir/status" version)
        [[ -n $gateway_version ]] || gateway_version="unavailable"
    else
        gateway_version="unavailable-status-$status_probe"
    fi
fi

responses_shape=$(classify_body_shape "$workdir/responses")

responses_state=$(resolve_route_state "$responses_status" "$control_status")

if [[ $json -eq 1 ]]; then
    emit_json_record
else
    emit_text_record
fi

if [[ $health_status == 000 ]]; then
    exit 3
fi
exit 0
