'use strict';
// WI#1217 — Jobs -> Activity view rendering.
//
// Exercises the shipped app.js regions (buffer cap + listener, and the whole
// Activity renderer) against a stub DOM and a stub transport. No browser and no
// server are involved: every case is a deterministic local UI check.
//
//   node ic/scripts/tests/test-job-activity-cursor.js

const fs = require('fs');
const path = require('path');
const vm = require('vm');

// Both Activity shell entry points accept an optional renderer path.
const APP_JS = process.argv[2] || path.join(__dirname, '..', '..', 'src', 'channels', 'web', 'static', 'app.js');
const source = fs.readFileSync(APP_JS, 'utf8');

function slice(startMarker, endMarker) {
  const start = source.indexOf(startMarker);
  if (start < 0) throw new Error('start marker not found: ' + startMarker);
  const end = source.indexOf(endMarker, start);
  if (end < 0) throw new Error('end marker not found: ' + endMarker);
  return source.slice(start, end);
}

const BUFFER_REGION = slice('const JOB_EVENTS_CAP = 500;', 'const MEMORY_SEARCH_QUERY_MAX_LENGTH');
const OPEN_REGION = slice('let jobDetailRequestSeq = 0;', 'function closeJobDetail() {');
const ACTIVITY_REGION = slice('let activityCurrentJobId = null;', 'function sendJobPrompt(jobId, done) {');
const ESCAPE_REGION = slice('function escapeHtml(str) {', 'function escapeAttr(value) {');
// The listener block ends with the enclosing function's closing brace.
const LISTENER_REGION = slice('const jobEventTypes = [', '// Check if an SSE event belongs')
  .replace(/\}\s*$/, '');

// --- stub DOM ---------------------------------------------------------------

function makeElement(tag) {
  const el = {
    tagName: tag,
    className: '',
    style: {},
    children: [],
    attributes: {},
    scrollTop: 0,
    scrollHeight: 100,
    _html: '',
    _text: '',
    get innerHTML() { return this._html; },
    set innerHTML(v) { this._html = String(v); this.children = []; },
    get textContent() { return this._text; },
    set textContent(v) { this.children = []; this._text = String(v); this._html = String(v)
      .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;'); },
    get firstChild() { return this.children.length > 0 ? this.children[0] : null; },
    setAttribute(name, value) { this.attributes[name] = String(value); },
    getAttribute(name) { return Object.prototype.hasOwnProperty.call(this.attributes, name)
      ? this.attributes[name] : null; },
    querySelector() { return null; },
    addEventListener() {},
    appendChild(child) { this.children.push(child); return child; },
    replaceChild(node, old) {
      const index = this.children.indexOf(old);
      if (index < 0) throw new Error('missing row to replace');
      this.children[index] = node;
    },
    insertBefore(node, ref) {
      const idx = ref ? this.children.indexOf(ref) : this.children.length;
      const incoming = node.isFragment ? node.children : [node];
      this.children.splice(idx < 0 ? this.children.length : idx, 0, ...incoming);
      return node;
    },
  };
  return el;
}

function makeFragment() {
  const frag = makeElement('#fragment');
  frag.isFragment = true;
  return frag;
}

function visibleText(el) {
  return String(el.innerHTML)
    .replace(/<[^>]*>/g, '')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&amp;/g, '&')
    .trim();
}

function buildSandbox() {
  const byId = new Map();
  const document = {
    createElement: (tag) => makeElement(tag),
    createDocumentFragment: () => makeFragment(),
    getElementById: (id) => (byId.has(id) ? byId.get(id) : null),
    querySelectorAll: () => {
      const terminal = byId.get('activity-terminal');
      if (!terminal) return [];
      return terminal.children.filter((c) => String(c.className).includes('activity-event'));
    },
  };

  const sandbox = {
    document,
    console,
    JSON,
    Math,
    Date,
    Set,
    Map,
    Array,
    String,
    Object,
    Promise,
    setTimeout: (fn, ms) => sandbox.__timers.push({ fn, ms }),
    clearTimeout: (id) => { sandbox.__timers[id - 1] = null; },
    currentTab: 'jobs',
    currentJobId: null,
    currentJobSubTab: 'activity',
    jobListRefreshTimer: null,
    loadJobs: () => {},
    apiFetch: () => Promise.reject(new Error('no transport configured')),
    __byId: byId,
    __timers: [],
  };
  vm.createContext(sandbox);

  const prelude = `
    let jobEvents = new Map();
    ${BUFFER_REGION}
    ${ESCAPE_REGION}
    ${OPEN_REGION}
    ${ACTIVITY_REGION}
    function connectJobEventListeners(eventSource) {
      ${LISTENER_REGION}
    }
  `;
  vm.runInContext(prelude, sandbox);

  // The renderer builds its DOM through container.innerHTML; the stub hands
  // back the ids it just declared.
  sandbox.__makeContainer = () => {
    const container = makeElement('div');
    byId.clear();
    const filter = makeElement('select');
    filter.value = 'all';
    byId.set('activity-type-filter', filter);
    byId.set('activity-terminal', makeElement('div'));
    byId.set('activity-autoscroll', { checked: true });
    byId.set('activity-prompt-input', makeElement('input'));
    byId.set('activity-send-btn', makeElement('button'));
    byId.set('activity-done-btn', makeElement('button'));
    return container;
  };
  return sandbox;
}

// --- harness ---------------------------------------------------------------

let failures = 0;
let checks = 0;

function check(name, actual, expected) {
  checks += 1;
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    failures += 1;
    console.log('FAIL ' + name + '\n  expected ' + e + '\n  actual   ' + a);
  } else {
    console.log('ok   ' + name);
  }
}

function makeRig() {
  const sandbox = buildSandbox();
  const listeners = new Map();
  const eventSource = {
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
  };
  vm.runInContext('connectJobEventListeners', sandbox)(eventSource);

  const pending = [];
  sandbox.apiFetch = (url) => new Promise((resolve, reject) => {
    pending.push({ resolve, reject, jobId: url.split('/')[3] });
  });

  let next = 0;
  const rig = {
    sandbox,
    pending,
    deliver(type, data) {
      for (const fn of listeners.get(type) || []) fn({ data: JSON.stringify(data) });
    },
    status(jobId, message, n = ++next) {
      rig.deliver('job_status', { job_id: jobId, message, event_id: eventId(n) });
    },
    result(jobId, status, n = ++next) {
      rig.deliver('job_result', { job_id: jobId, status, event_id: eventId(n) });
    },
    cleanupTimers() { return sandbox.__timers.filter((t) => t && t.ms === 60000); },
    fireCleanup() {
      const timers = rig.cleanupTimers();
      if (timers.length !== 1) throw new Error('expected one pending cleanup timer');
      sandbox.clearTimeout(sandbox.__timers.indexOf(timers[0]) + 1);
      timers[0].fn();
    },
    open(jobId) {
      const container = sandbox.__makeContainer();
      sandbox.currentJobSubTab = 'activity';
      vm.runInContext('renderJobActivity', sandbox)(container, { id: jobId, can_prompt: false });
    },
    resolveHistory(index, events, jobId = pending[index].jobId) {
      pending[index].resolve({ job_id: jobId, events });
    },
    rejectHistory(index) { pending[index].reject(new Error('boom')); },
    rows() {
      const terminal = sandbox.__byId.get('activity-terminal');
      return terminal ? terminal.children : [];
    },
    visible() { return rig.rows().map(visibleText); },
    buffer(jobId) {
      return vm.runInContext('jobEvents.get(' + JSON.stringify(jobId) + ') || []', sandbox);
    },
    flush() { return new Promise((r) => setImmediate(r)); },
  };
  return rig;
}

// The sortable prefix is assigned before the asynchronous database insertion.
// A row's database ID may have a different order.
function eventId(n) {
  return String(n).padStart(19, '0') + '-12345678-0000-4000-8000-000000000000';
}

let dbId = 0;
function storedRow(type, data, n) {
  return { id: ++dbId, event_id: n == null ? null : eventId(n),
    event_type: type, data, created_at: '2026-12-18T00:00:00Z' };
}

async function main() {
  // 1. Rendering survives the cap, and the terminal result stays visible.
  for (const prefill of [499, 500, 501, 600, 1000, 1100]) {
    const rig = makeRig();
    for (let i = 1; i <= prefill; i++) rig.status('A', 's' + i);
    rig.open('A');
    rig.result('A', 'completed');
    rig.status('A', 'after');
    await rig.flush();
    const seen = rig.visible();
    // Rows evicted before the view opened were never renderable; everything the
    // buffer held at open time, plus both arrivals, must be shown in order.
    check('cap ' + prefill + ': buffer plus both arrivals',
      seen.length, Math.min(prefill, 500) + 2);
    check('cap ' + prefill + ': terminal result visible', seen[seen.length - 2], 'completed');
    check('cap ' + prefill + ': last arrival visible', seen[seen.length - 1], 'after');
    check('cap ' + prefill + ': result present once',
      seen.filter((t) => t === 'completed').length, 1);
    check('cap ' + prefill + ': no repeated rows',
      new Set(seen).size, seen.length);
    // The statuses must be contiguous, oldest retained first: no skips.
    const firstNum = Number(seen[0].slice(1));
    const contiguous = seen.slice(0, -2).every((t, i) => Number(t.slice(1)) === firstNum + i);
    check('cap ' + prefill + ': statuses contiguous from s' + firstNum, contiguous, true);
  }

  // 2. More than one buffer's worth arrives while the view is open.
  {
    const rig = makeRig();
    rig.open('A');
    for (let i = 1; i <= 1200; i++) rig.status('A', 's' + i);
    rig.result('A', 'completed');
    await rig.flush();
    const seen = rig.visible();
    check('1200 live rows all rendered', seen.length, 1201);
    check('1200 live rows in order', seen.slice(0, 3).concat(seen.slice(-3)),
      ['s1', 's2', 's3', 's1199', 's1200', 'completed']);
    check('1200 live rows buffered at cap', rig.buffer('A').length, 500);
  }

  // 3. A detached view's late history cannot move the visible job.
  for (const mode of ['resolve', 'reject']) {
    const rig = makeRig();
    rig.open('A');                       // A's history is held
    rig.status('A', 'a1');
    rig.status('A', 'a2');
    rig.status('A', 'a3');
    rig.open('B');
    rig.resolveHistory(1, []);           // B's own history
    await rig.flush();
    rig.status('B', '100');
    if (mode === 'resolve') rig.resolveHistory(0, []);
    else rig.rejectHistory(0);
    await rig.flush();                   // A's late callback runs here
    rig.status('B', '101');
    rig.status('B', '102');
    await rig.flush();
    check('cross-job late history (' + mode + ')', rig.visible(), ['100', '101', '102']);
  }

  // A stale detail response must not create another Activity view (or close
  // the active one on rejection), even when returning to the same job.
  for (const mode of ['resolve', 'reject']) {
    const rig = makeRig();
    const opened = [];
    rig.sandbox.renderJobDetail = (job) => opened.push(job.title);
    rig.sandbox.addMessage = () => opened.push('error');
    rig.sandbox.closeJobDetail = () => opened.push('closed');
    const open = vm.runInContext('openJobDetail', rig.sandbox);
    rig.status('B', 'before click');
    open('A');
    open('B');
    open('A');
    rig.pending[2].resolve({ id: 'A', title: 'new A' });
    await rig.flush();
    if (mode === 'resolve') rig.pending[0].resolve({ id: 'A', title: 'old A' });
    else rig.rejectHistory(0);
    rig.pending[1].resolve({ id: 'B', title: 'B' });
    await rig.flush();
    check('stale detail (' + mode + ') cannot replace the selected view', opened, ['new A']);
    check('opening detail cancels queued list refresh', rig.sandbox.__timers.some(
      (timer) => timer && timer.ms === 200), false);
  }

  // 3b. Same, with A's late reply carrying rows.
  {
    const rig = makeRig();
    rig.open('A');
    rig.status('A', 'a1');
    rig.open('B');
    rig.resolveHistory(1, []);
    await rig.flush();
    rig.status('B', '100');
    rig.resolveHistory(0, [storedRow('status', { message: 'a1' }),
      storedRow('status', { message: 'a2' })]);
    await rig.flush();
    rig.status('B', '101');
    await rig.flush();
    check('cross-job late history with rows', rig.visible(), ['100', '101']);
  }

  // 4. Leaving and returning to the tab.
  {
    const rig = makeRig();
    rig.open('A');
    rig.status('A', '1');
    rig.sandbox.currentJobSubTab = 'files';   // leave the tab
    rig.status('A', '2');
    rig.open('A');                            // return to activity
    rig.resolveHistory(0, [storedRow('status', { message: 'stale' }, 7)]);
    rig.resolveHistory(1, [storedRow('status', { message: '2' }, 2)]);
    rig.status('A', '3');
    await rig.flush();
    check('leaving and returning', rig.visible(), ['1', '2', '3']);
  }

  // 5. Prefilled buffer plus a late history reply.
  {
    const rig = makeRig();
    for (let i = 1; i <= 3; i++) rig.status('A', 'p' + i);
    rig.open('A');
    rig.status('A', 'live1');
    rig.resolveHistory(0, [storedRow('status', { message: 'p1' }, 1),
      storedRow('status', { message: 'p2' }, 2),
      storedRow('status', { message: 'p3' }, 3)]);
    rig.status('A', 'live2');
    await rig.flush();
    check('prefilled buffer, late history', rig.visible(),
      ['p1', 'p2', 'p3', 'live1', 'live2']);
  }

  // 6. Stored/live overlap: one event in both is shown once.
  {
    const rig = makeRig();
    rig.open('A');
    rig.status('A', 'one');
    rig.resolveHistory(0, [storedRow('status', { message: 'one' }, 1)]);
    await rig.flush();
    check('single overlapping event', rig.visible(), ['one']);
  }

  // 7. Partial overlap keeps order and drops only the duplicate.
  {
    const rig = makeRig();
    rig.open('A');
    rig.status('A', '2', 2);
    rig.status('A', '3', 3);
    rig.resolveHistory(0, [storedRow('status', { message: '1' }, 1),
      storedRow('status', { message: '2' }, 2)]);
    await rig.flush();
    check('partial overlap order', rig.visible(), ['1', '2', '3']);
  }

  // 8. Distinct identical messages survive.
  {
    const rig = makeRig();
    rig.open('A');
    rig.status('A', 'same');
    rig.status('A', 'same');
    rig.resolveHistory(0, [storedRow('status', { message: 'same' }, 1),
      storedRow('status', { message: 'same' }, 2)]);
    await rig.flush();
    check('two identical messages stay two', rig.visible(), ['same', 'same']);
  }

  // 9. History older than the buffer is still shown in front.
  {
    const rig = makeRig();
    rig.open('A');
    rig.resolveHistory(0, [storedRow('status', { message: 'old1' }),
      storedRow('status', { message: 'old2' })]);
    rig.status('A', 'new1');
    await rig.flush();
    check('history first, live after', rig.visible(), ['old1', 'old2', 'new1']);
  }

  // 10. A rejected history still catches up with live events.
  {
    const rig = makeRig();
    rig.open('A');
    rig.rejectHistory(0);
    rig.status('A', 'x');
    rig.status('A', 'y');
    await rig.flush();
    check('rejected history', rig.visible(), ['x', 'y']);
  }

  // 11. A fresh buffer for a still-visible job (cleanup fired mid-view).
  {
    const rig = makeRig();
    rig.open('A');
    for (let i = 1; i <= 25; i++) rig.status('A', 's' + i);
    rig.result('A', 'completed');            // arms the cleanup timer
    rig.fireCleanup();
    rig.status('A', '101');
    rig.status('A', '102');
    rig.result('A', 'completed');
    await rig.flush();
    const seen = rig.visible();
    check('cleanup mid-view keeps 101 and 102',
      seen.filter((t) => t === '101' || t === '102'), ['101', '102']);
    check('cleanup mid-view keeps both results',
      seen.filter((t) => t === 'completed').length, 2);
  }

  // 12. Only one cleanup timer per job survives a second result. The listener
  // also arms a job-list debounce, so both result deliveries are counted and
  // the cleanup timers are told apart by the jobEvents map they clear.
  {
    const rig = makeRig();
    rig.result('A', 'completed');
    const stale = rig.cleanupTimers()[0];
    rig.status('A', 'another prompt');
    stale.fn();
    check('older timer cannot clear follow-up events', rig.buffer('A').length, 2);
    rig.result('A', 'completed');
    check('one live cleanup timer', rig.cleanupTimers().length, 1);
    // Firing it clears the buffer once; nothing older is left to fire later.
    rig.fireCleanup();
    check('cleanup cleared the buffer', rig.buffer('A').length, 0);
    rig.status('A', 'after-cleanup');
    check('events after cleanup still buffer', rig.buffer('A').length, 1);
  }

  // 13. Filtering, scroll and escaping are preserved.
  {
    const rig = makeRig();
    rig.open('A');
    const filter = rig.sandbox.__byId.get('activity-type-filter');
    filter.value = 'status';
    rig.status('A', 'keep');
    rig.deliver('job_message', { job_id: 'A', role: 'assistant', content: 'hide <b>' });
    await rig.flush();
    const terminal = rig.sandbox.__byId.get('activity-terminal');
    const hidden = terminal.children.filter((c) => c.style.display === 'none');
    check('filter hides non-matching rows', hidden.length, 1);
    check('escaped content is not markup',
      terminal.children[terminal.children.length - 1].innerHTML.includes('&lt;b&gt;'), true);
    check('auto-scroll applied', terminal.scrollTop, terminal.scrollHeight);
  }

  // BDZ-1: history and SSE can each be the first delivery. Equal text and
  // equal tool output can also belong to genuinely different operations.
  for (const historyFirst of [true, false]) {
    const rig = makeRig();
    rig.open('A');
    const read = { tool_name: 'read', output: 'empty' };
    const history = async () => {
      rig.resolveHistory(0, [
        storedRow('status', { message: 'repeat' }, 1),
        storedRow('tool_result', { ...read, success: false }, 3),
        storedRow('status', { message: 'shared' }, 5),
      ]);
      await rig.flush();
    };
    if (historyFirst) await history();
    rig.status('A', 'repeat', 2);
    rig.deliver('job_tool_result', { job_id: 'A', event_id: eventId(4), ...read, success: true });
    rig.status('A', 'shared', 5);
    if (!historyFirst) await history();
    const order = historyFirst ? 'history first' : 'live first';
    const rows = rig.sandbox.__byId.get('activity-terminal').children;
    check(order + ': only the shared ID collapses', rows.map((r) => r.getAttribute('data-activity-id')),
      [1, 2, 3, 4, 5].map(eventId));
    check(order + ': independent identical statuses', rig.visible().slice(0, 2), ['repeat', 'repeat']);
    check(order + ': failed read survives later success', rows.slice(2, 4).map(
      (row) => row.innerHTML.includes('activity-tool-error')), [true, false]);
  }

  {
    const rig = makeRig();
    rig.open('A');
    const tool = { tool_name: 'read', output: 'empty' };
    rig.deliver('job_tool_result', { job_id: 'A', event_id: eventId(1), ...tool });
    rig.resolveHistory(0, [storedRow('tool_result', { ...tool, success: false }, 1)]);
    await rig.flush();
    const rows = rig.sandbox.__byId.get('activity-terminal').children;
    check('stored outcome enriches a single live row', rows.map(
      (r) => r.innerHTML.includes('activity-tool-error')), [true]);
  }

  // BDZ-2: partial overlap, gaps in either stream, and out-of-order writes.
  for (const [live, saved] of [
    [[1, 3], [1, 2, 3]], [[1], [1, 2]], [[2], [3, 1]], [[2, 4], [5, 3, 1, 2]],
  ]) {
    for (const historyFirst of [true, false]) {
      const rig = makeRig();
      rig.open('A');
      const history = async () => {
        rig.resolveHistory(0, saved.map((n) => storedRow('status', { message: String(n) }, n)));
        await rig.flush();
      };
      if (historyFirst) await history();
      for (const n of live) rig.status('A', String(n), n);
      if (!historyFirst) await history();
      check(`merge live ${live}, saved ${saved}, historyFirst=${historyFirst}`, rig.visible(),
        Array.from(new Set(live.concat(saved))).sort((a, b) => a - b).map(String));
    }
  }

  // BDZ-3: the actual listener's 60-second callback runs before the request
  // settles, including when the only row was buffered before opening.
  for (const prefilled of [true, false]) {
    for (const mode of ['empty', 'rejected', 'overlap']) {
      const rig = makeRig();
      if (prefilled) rig.result('A', 'completed', 1);
      rig.open('A');
      if (!prefilled) rig.result('A', 'completed', 1);
      rig.fireCleanup();
      if (mode === 'rejected') rig.rejectHistory(0);
      else rig.resolveHistory(0, mode === 'empty' ? [] : [storedRow('result', { status: 'completed' }, 1)]);
      await rig.flush();
      check(`cleanup during ${mode} history, prefilled=${prefilled}`, rig.visible(), ['completed']);
      check('expired buffer stays empty', rig.buffer('A').length, 0);
    }
  }
  for (const count of [500, 1100]) {
    const rig = makeRig();
    rig.open('A');
    const saved = [];
    for (let n = 1; n <= count; n++) {
      rig.status('A', 's' + n, n);
      saved.push(storedRow('status', { message: 's' + n }, n));
    }
    rig.result('A', 'completed', count + 1);
    saved.push(storedRow('result', { status: 'completed' }, count + 1));
    rig.resolveHistory(0, saved.reverse());
    await rig.flush();
    check(count + ' statuses plus result, full delayed overlap', rig.visible(),
      Array.from({ length: count }, (_, i) => 's' + (i + 1)).concat('completed'));
    check('history does not grow the capped buffer', rig.buffer('A').length, 500);
  }

  {
    const rig = makeRig();
    rig.open('A');
    rig.result('A', 'error', 1);  // /event
    rig.result('A', 'failed', 1); // /complete
    rig.open('A');
    rig.resolveHistory(1, [storedRow('result', { status: 'error', success: false, message: 'failed' }, 1)]);
    await rig.flush();
    check('one container completion across both endpoints and reopen', rig.visible(), ['failed']);
    const acp = { status: 'completed', session_id: 's1' };
    for (const n of [2, 3]) rig.deliver('job_result', { job_id: 'A', event_id: eventId(n), ...acp });
    check('distinct ACP prompts in the same session survive', rig.visible().slice(1),
      ['completed session: s1', 'completed session: s1']);
  }

  {
    const rig = makeRig();
    rig.open('A');
    rig.status('A', 'only A', 1);
    rig.status('B', 'only B', 1);
    rig.resolveHistory(0, [storedRow('status', { message: 'wrong job' }, 2)], 'B');
    await rig.flush();
    check('misrouted history is ignored', rig.visible(), ['only A']);
    rig.open('B');
    rig.resolveHistory(1, [storedRow('status', { message: 'only B' }, 1)]);
    await rig.flush();
    check('matching IDs are scoped to the current job', rig.visible(), ['only B']);
  }

  {
    const rig = makeRig();
    rig.open('A');
    rig.result('A', 'completed');
    vm.runInContext('clearJobActivity()', rig.sandbox);
    rig.resolveHistory(0, [storedRow('status', { message: 'old owner' }, 2)]);
    await rig.flush();
    check('expired owner has no rows, buffer or timers', [rig.visible(), rig.buffer('A').length,
      rig.cleanupTimers().length], [[], 0, 0]);
  }

  {
    const rig = makeRig();
    rig.open('A');
    rig.status('A', 'tick 7 dispatched', 1);
    rig.resolveHistory(0, [storedRow('cron_tick', { tick_index: 7 }, 1)]);
    await rig.flush();
    check('structured history replaces its live status projection', rig.visible(), ['{"tick_index":7}']);
  }

  {
    const rig = makeRig();
    rig.open('A');
    rig.resolveHistory(0, [storedRow('status', null, 1),
      storedRow('result', { success: false, message: 'failed' }, 2)]);
    await rig.flush();
    check('an empty worker payload cannot hide the following result', rig.visible(), ['', 'failed']);
  }

  {
    const rig = makeRig();
    rig.open('A');
    const terminal = rig.sandbox.__byId.get('activity-terminal');
    rig.sandbox.__byId.get('activity-autoscroll').checked = false;
    rig.sandbox.__byId.get('activity-type-filter').value = 'message';
    rig.status('A', 'repeat', 2);
    rig.deliver('job_status', { job_id: 'A', message: 'local' });
    rig.resolveHistory(0, [storedRow('status', { message: 'repeat', event_id: eventId(2) }),
      storedRow('status', { message: '<before>' }, 1)]);
    await rig.flush();
    rig.status('A', 'repeat', 2);
    check('legacy rows and nested worker IDs cannot suppress events', rig.visible(),
      ['repeat', '<before>', 'repeat', 'local']);
    check('filter applied to inserted rows', terminal.children.every((c) => c.style.display === 'none'), true);
    check('inserted history escaped', terminal.children[1].innerHTML.includes('&lt;before&gt;'), true);
    check('disabled auto-scroll preserved', terminal.scrollTop, 0);
  }

  console.log('\n' + (checks - failures) + '/' + checks + ' checks passed');
  if (failures > 0) process.exit(1);
}

// Keep the outcome tests on the same DOM, history transport and SSE listener.
module.exports = { makeRig, eventId, storedRow };
if (require.main === module) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
