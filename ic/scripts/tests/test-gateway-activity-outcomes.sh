#!/usr/bin/env bash
# WI#1214: render matching history and SSE payloads through the shipped Activity tab.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
node - "${1:-$ROOT/src/channels/web/static/app.js}" "$ROOT/scripts/tests/test-job-activity-cursor.js" <<'NODE'
const assert = require('node:assert/strict');
const { makeRig, eventId, storedRow } = require(process.argv[3]);

async function check(type, stored, live, outcome, fallback) {
  // Keep both unstamped controls. Only the paired deliveries share an ID.
  for (const order of [['history'], ['live'], ['history', 'live'], ['live', 'history']]) {
    const rig = makeRig();
    const stamped = order.length === 2;
    rig.open('job');
    for (const source of order) {
      if (source === 'history') {
        rig.resolveHistory(0, [storedRow(type, stored, stamped ? 1 : null)]);
      } else {
        rig.deliver('job_' + type, { job_id: 'job', ...live, event_id: stamped ? eventId(1) : undefined });
        if (!stamped) rig.resolveHistory(0, []);
      }
      await rig.flush();
      const rows = rig.rows();
      assert.equal(rows.length, 1, `${type}: ${order} after ${source}`);
      assert.equal(rows[0].getAttribute('data-activity-id'), stamped ? eventId(1) : null);
      const html = rows[0].innerHTML;
      assert.ok(html.includes(`data-outcome="${outcome}"`), html);
      if (fallback) assert.ok(html.includes(`>${fallback}</span>`), html);
    }
    if (stored.content && order.includes('history')) assert.equal(rig.visible()[0], stored.content);
  }
}

(async () => {
  await check('result', {}, { status: 'unknown' }, 'unknown', 'unknown');
  await check('result', { message: 'Finished' }, { status: 'unknown' }, 'unknown');
  await check('result', { content: 'Completed: legacy' }, { status: 'unknown' }, 'unknown');
  await check('result', { status: 'completed' }, { status: 'completed' }, 'success');
  await check('tool_result', { status: 'failed' }, { success: false }, 'failure');
  await check('tool_result', { status: 'failed', success: true }, { success: true }, 'success');
  await check('tool_result', { output: 'done' }, { output: 'done' }, 'unknown');
  for (const status of ['completed', 'failed', 'cancelled']) {
    const success = status === 'completed';
    const live = { status, success };
    await check('result', { ...live, content: 'worker: ' + status }, live, success ? 'success' : 'failure');
  }

  // Two ACP prompts can finish in the same session with the same status.
  const rig = makeRig();
  const data = { job_id: 'job', status: 'completed', session_id: 'session' };
  rig.deliver('job_result', data);
  rig.deliver('job_result', data);
  rig.open('job');
  rig.resolveHistory(0, []);
  await rig.flush();
  assert.equal(rig.rows().length, 2);
})().catch(error => { console.error(error); process.exitCode = 1; });
NODE
