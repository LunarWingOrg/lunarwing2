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

const APP_JS = path.join(__dirname, '..', '..', 'src', 'channels', 'web', 'static', 'app.js');
const source = fs.readFileSync(APP_JS, 'utf8');

function slice(startMarker, endMarker) {
  const start = source.indexOf(startMarker);
  if (start < 0) throw new Error('start marker not found: ' + startMarker);
  const end = source.indexOf(endMarker, start);
  if (end < 0) throw new Error('end marker not found: ' + endMarker);
  return source.slice(start, end);
}

const BUFFER_REGION = slice('const JOB_EVENTS_CAP = 500;', 'const MEMORY_SEARCH_QUERY_MAX_LENGTH');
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
    set textContent(v) { this._text = String(v); this._html = String(v)
      .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;'); },
    get firstChild() { return this.children.length > 0 ? this.children[0] : null; },
    setAttribute(name, value) { this.attributes[name] = String(value); },
    getAttribute(name) { return Object.prototype.hasOwnProperty.call(this.attributes, name)
      ? this.attributes[name] : null; },
    addEventListener() {},
    appendChild(child) { this.children.push(child); return child; },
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
    setTimeout: () => 0,
    clearTimeout: () => {},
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
  sandbox.apiFetch = () => new Promise((resolve, reject) => {
    pending.push({ resolve, reject });
  });

  const rig = {
    sandbox,
    pending,
    deliver(type, data) {
      for (const fn of listeners.get(type) || []) fn({ data: JSON.stringify(data) });
    },
    status(jobId, message) { rig.deliver('job_status', { job_id: jobId, message }); },
    result(jobId, status) { rig.deliver('job_result', { job_id: jobId, status }); },
    open(jobId) {
      const container = sandbox.__makeContainer();
      sandbox.currentJobSubTab = 'activity';
      vm.runInContext('renderJobActivity', sandbox)(container, { id: jobId, can_prompt: false });
    },
    resolveHistory(index, events) { pending[index].resolve({ events }); },
    rejectHistory(index) { pending[index].reject(new Error('boom')); },
    visible() {
      const terminal = sandbox.__byId.get('activity-terminal');
      return terminal ? terminal.children.map(visibleText) : [];
    },
    buffer(jobId) {
      return vm.runInContext('jobEvents.get(' + JSON.stringify(jobId) + ') || []', sandbox);
    },
    flush() { return new Promise((r) => setImmediate(r)); },
  };
  return rig;
}

function storedRow(type, data) {
  return { id: 1, event_type: type, data, created_at: '2026-12-18T00:00:00Z' };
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
      seen.length, prefill < 500 ? prefill + 2 : 501);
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
    rig.open('A');                            // re-render as files: view replaced
    rig.sandbox.currentJobSubTab = 'activity';
    rig.open('A');                            // return to activity
    rig.resolveHistory(0, []);
    rig.status('A', '2');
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
    rig.resolveHistory(0, [storedRow('status', { message: 'p1' }),
      storedRow('status', { message: 'p2' }),
      storedRow('status', { message: 'p3' })]);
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
    rig.resolveHistory(0, [storedRow('status', { message: 'one' })]);
    await rig.flush();
    check('single overlapping event', rig.visible(), ['one']);
  }

  // 7. Partial overlap keeps order and drops only the duplicate.
  {
    const rig = makeRig();
    rig.open('A');
    rig.status('A', '2');
    rig.status('A', '3');
    rig.resolveHistory(0, [storedRow('status', { message: '1' }),
      storedRow('status', { message: '2' })]);
    await rig.flush();
    check('partial overlap order', rig.visible(), ['1', '2', '3']);
  }

  // 8. Distinct identical messages survive.
  {
    const rig = makeRig();
    rig.open('A');
    rig.status('A', 'same');
    rig.status('A', 'same');
    rig.resolveHistory(0, [storedRow('status', { message: 'same' }),
      storedRow('status', { message: 'same' })]);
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
    vm.runInContext('jobEvents.delete("A")', rig.sandbox);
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
    const armed = [];
    rig.sandbox.setTimeout = (fn, ms) => { armed.push({ fn, ms }); return armed.length; };
    rig.sandbox.clearTimeout = (id) => { armed[id - 1] = null; };
    rig.result('A', 'completed');
    rig.result('A', 'completed');
    const cleanup = armed.filter((t) => t && t.ms === 60000);
    check('one live cleanup timer', cleanup.length, 1);
    // Firing it clears the buffer once; nothing older is left to fire later.
    cleanup[0].fn();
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

  console.log('\n' + (checks - failures) + '/' + checks + ' checks passed');
  if (failures > 0) process.exit(1);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
