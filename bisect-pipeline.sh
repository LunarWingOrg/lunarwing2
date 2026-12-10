#!/usr/bin/env bash
# Bisect pipeline failure for lunarwing2 GitLab CI
# Usage: ./bisect-pipeline.sh <good_commit> [bad_commit]
# Triggers detached pipeline per commit, tracks first failure
set -euo pipefail

GOOD="${1:-}"
BAD="${2:-HEAD}"
REPO="${CI_PROJECT_PATH:-chrismcfee/lunarwing}"
TOKEN="${GITLAB_TOKEN:-${CI_JOB_TOKEN:-}}"
API="${CI_API_V4_URL:-https://gitlab.com/api/v4}"
BRANCH="${CI_DEFAULT_BRANCH:-main}"

if [[ -z "$GOOD" ]]; then
  echo "Usage: $0 <good_commit> [bad_commit]"
  exit 1
fi

if [[ -z "$TOKEN" ]]; then
  echo "Need GITLAB_TOKEN or CI_JOB_TOKEN"
  exit 1
fi

log() { echo "[$(date -Isec)] $*"; }

# Run pipeline for specific commit, detached (won't cancel others)
trigger() {
  local sha="$1"
  local resp
  resp=$(curl -s -X POST "${API}/projects/$(echo "$REPO" | sed 's|/|%2F|g')/pipeline" \
    -H "PRIVATE-TOKEN: $TOKEN" \
    -d "ref=$BRANCH" -d "sha=$sha" -d "variables[BISECT_RUN]=1")
  local iid=$(echo "$resp" | jq -r '.iid // empty')
  if [[ -n "$iid" ]]; then
    echo "$iid"
  else
    echo "FAIL:$resp" >&2
    echo ""
  fi
}

# Poll pipeline status for iid
wait_pipeline() {
  local iid="$1"
  local max_wait="${2:-7200}"  # 2h max per commit
  local waited=0
  while (( waited < max_wait )); do
    local status
    status=$(curl -s "${API}/projects/$(echo "$REPO" | sed 's|/|%2F|g')/pipelines/$iid" \
      -H "PRIVATE-TOKEN: $TOKEN" | jq -r '.status')
    case "$status" in
      success) echo "PASS"; return 0 ;;
      failed|canceled) echo "FAIL"; return 1 ;;
      *) sleep 60; waited=$((waited+60)) ;;
    esac
  done
  echo "TIMEOUT"
  return 2
}

log "Bisect range: $GOOD .. $BAD"
git bisect start "$BAD" "$GOOD" 2>/dev/null || true

while true; do
  SHA=$(git rev-parse HEAD)
  log "Testing $SHA"
  IID=$(trigger "$SHA")
  if [[ -z "$IID" || "$IID" == FAIL:* ]]; then
    log "Trigger failed for $SHA"
    git bisect bad "$SHA"
    break
  fi
  RESULT=$(wait_pipeline "$IID" 7200)
  if [[ "$RESULT" == "PASS" ]]; then
    log "PASS at $SHA"
    git bisect good "$SHA"
  else
    log "FAIL/TIMEOUT at $SHA"
    git bisect bad "$SHA"
  fi
  REMAINING=$(git bisect visualize 2>/dev/null | grep -c "bisect" || echo "0")
  if [[ "$REMAINING" -lt 3 ]]; then break; fi
done

log "Bisect complete. First bad:"
git bisect log | head -20
git bisect reset 2>/dev/null || true
