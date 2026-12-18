#!/usr/bin/env bash
# WI#1217 — Jobs -> Activity view: bounded buffering, detached views and the
# stored/live overlap. Runs the shipped app.js regions against a stub DOM.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
exec node "$ROOT/scripts/tests/test-job-activity-cursor.js" "$@"
