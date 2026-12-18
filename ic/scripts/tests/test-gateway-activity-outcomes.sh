#!/usr/bin/env bash
# WI#1214: render matching history and SSE payloads through the shipped Activity tab.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
node - "${1:-$ROOT/src/channels/web/static/app.js}" <<'NODE'
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const source = fs.readFileSync(process.argv[2], 'utf8');
const start = source.indexOf('let activityCurrentJobId');
const end = source.indexOf('function refreshActivityTab(', start);
assert(start >= 0 && end > start);
const rows = [];
const terminal = {
  appendChild: el => rows.push(el.innerHTML),
  insertBefore: fragment => rows.unshift(...fragment.rows),
};
const context = {
  document: {
    createElement: () => ({ setAttribute() {}, style: {} }),
    createDocumentFragment: () => ({ rows: [], appendChild(el) { this.rows.push(el.innerHTML); } }),
    getElementById: id => id === 'activity-terminal' ? terminal :
      id === 'activity-type-filter' ? { value: 'all', addEventListener() {} } : null,
  },
  escapeHtml: String,
  jobEvents: new Map(),
};
vm.runInNewContext(source.slice(start, end), context);

async function check(type, stored, live, outcome, fallback) {
  async function render(history, events) {
    rows.length = 0;
    context.apiFetch = async () => ({ events: history });
    context.jobEvents.set('job', events);
    context.renderJobActivity({}, { id: 'job' });
    await new Promise(setImmediate);
    assert.equal(rows.length, 1);
    assert.ok(rows[0].includes(`data-outcome="${outcome}"`), rows[0]);
    if (fallback) assert.ok(rows[0].includes(`>${fallback}</span>`), rows[0]);
  }
  await render([{ event_type: type, data: stored }], []);
  await render([], [{ type: 'job_' + type, data: live, seq: 1 }]);
}

(async () => {
  await check('result', {}, { status: 'unknown' }, 'unknown', 'unknown');
  await check('result', { message: 'Finished' }, { status: 'unknown' }, 'unknown');
  await check('result', { status: 'completed' }, { status: 'completed' }, 'success');
  await check('tool_result', { status: 'failed' }, { success: false }, 'failure');
  await check('tool_result', { status: 'failed', success: true }, { success: true }, 'success');
  await check('tool_result', { output: 'done' }, { output: 'done' }, 'unknown');

  // Two ACP prompts can finish in the same session with the same status.
  rows.length = 0;
  const data = { status: 'completed', session_id: 'session' };
  context.apiFetch = async () => ({ events: [] });
  context.jobEvents.set('job', [1, 2].map(seq => ({ type: 'job_result', data, seq })));
  context.renderJobActivity({}, { id: 'job' });
  await new Promise(setImmediate);
  assert.equal(rows.length, 2);
})().catch(error => { console.error(error); process.exitCode = 1; });
NODE
