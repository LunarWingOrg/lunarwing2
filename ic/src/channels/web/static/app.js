// LunarWing Web Gateway - Client

// --- Theme Management (dark / light / system) ---
// Icon switching is handled by pure CSS via data-theme-mode on <html>.

function getSystemTheme() {
  return window.matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark';
}

const VALID_THEME_MODES = { dark: true, light: true, system: true };
let _themeTransitionTimer = null;

function beginThemeTransition() {
  document.body.classList.add('theme-transition');
  if (_themeTransitionTimer) clearTimeout(_themeTransitionTimer);
  _themeTransitionTimer = setTimeout(() => {
    document.body.classList.remove('theme-transition');
    _themeTransitionTimer = null;
  }, 350);
}

function getThemeMode() {
  const stored = localStorage.getItem('lunarwing-theme');
  return (stored && VALID_THEME_MODES[stored]) ? stored : 'system';
}

function resolveTheme(mode) {
  return mode === 'system' ? getSystemTheme() : mode;
}

function applyTheme(mode, animate) {
  if (animate) beginThemeTransition();
  const resolved = resolveTheme(mode);
  document.documentElement.setAttribute('data-theme', resolved);
  document.documentElement.setAttribute('data-theme-mode', mode);
  const titleKeys = { dark: 'theme.tooltipDark', light: 'theme.tooltipLight', system: 'theme.tooltipSystem' };
  const btn = document.getElementById('theme-toggle');
  if (btn) btn.title = (typeof I18n !== 'undefined' && titleKeys[mode]) ? I18n.t(titleKeys[mode]) : ('Theme: ' + mode);
  const announce = document.getElementById('theme-announce');
  if (announce) announce.textContent = (typeof I18n !== 'undefined') ? I18n.t('theme.announce', { mode: mode }) : ('Theme: ' + mode);
}

function toggleTheme() {
  const cycle = { dark: 'light', light: 'system', system: 'dark' };
  const current = getThemeMode();
  const next = cycle[current] || 'dark';
  localStorage.setItem('lunarwing-theme', next);
  applyTheme(next, true);
}

// Apply theme immediately (FOUC prevention is done via inline script in <head>,
// but we call again here to ensure tooltip is set after DOM is ready).
applyTheme(getThemeMode());

// Listen for OS theme changes — only re-apply when in 'system' mode.
const mql = window.matchMedia('(prefers-color-scheme: light)');
const onSchemeChange = function() {
  if (getThemeMode() === 'system') {
    applyTheme('system', true);
  }
};
if (mql.addEventListener) {
  mql.addEventListener('change', onSchemeChange);
} else if (mql.addListener) {
  mql.addListener(onSchemeChange);
}

// Bind theme toggle buttons (CSP-compliant — no inline onclick).
document.getElementById('theme-toggle').addEventListener('click', toggleTheme);
document.getElementById('settings-theme-toggle')?.addEventListener('click', () => {
  toggleTheme();
  const btn = document.getElementById('settings-theme-toggle');
  if (btn) {
    const mode = localStorage.getItem('lunarwing-theme') || 'system';
    btn.textContent = 'Theme: ' + mode.charAt(0).toUpperCase() + mode.slice(1);
  }
});

let token = '';
let eventSource = null;
let logEventSource = null;
let currentTab = 'chat';
let currentThreadId = null;
let currentThreadIsReadOnly = false;
let assistantThreadId = null;
let hasMore = false;
let oldestTimestamp = null;
// Row id of the oldest message on the current page. Paired with
// oldestTimestamp it pins an exact keyset boundary, so rows sharing that
// timestamp are not skipped when paging backwards (WI#1211).
let oldestMessageId = null;
let loadingOlder = false;
let sseHasConnectedBefore = false;
let jobEvents = new Map(); // job_id -> Array of events
let jobListRefreshTimer = null;
let pairingPollInterval = null;
let unreadThreads = new Map(); // thread_id -> unread count
let _loadThreadsTimer = null;
let _historyRequestSequence = 0;
let _pendingGateRequestSequence = 0;
let _pendingGateRevision = 0;
let _pendingGateRetryTimer = null;
let _pendingGates = new Map();
const _resolvedGateRequests = new Set();
const JOB_EVENTS_CAP = 500;
const JOB_EVENTS_CLEANUP_MS = 60000;
const jobEventsCleanupTimers = new Map(); // job_id -> pending cleanup timer
// Monotonic sequence shared by every buffered job event. The open Activity
// view remembers the last sequence it rendered instead of an array index, so
// eviction from the capped buffer (or a fresh buffer after cleanup) can never
// make it skip or repeat a row.
let jobEventSeq = 0;

// Drop a finished job's buffer after a viewing window. A later result for the
// same job re-arms the timer instead of stacking a second delete, so an older
// timer can never clear a buffer that newer events already replaced.
function scheduleJobEventsCleanup(jobId) {
  const pending = jobEventsCleanupTimers.get(jobId);
  if (pending) clearTimeout(pending);
  const timer = setTimeout(() => {
    if (jobEventsCleanupTimers.get(jobId) !== timer) return;
    jobEventsCleanupTimers.delete(jobId);
    jobEvents.delete(jobId);
  }, JOB_EVENTS_CLEANUP_MS);
  jobEventsCleanupTimers.set(jobId, timer);
}
const MEMORY_SEARCH_QUERY_MAX_LENGTH = 100;
let stagedImages = [];
let authFlowPending = false;
let _ghostSuggestion = '';
let currentSettingsSubtab = 'inference';
let caveponyMode = '';
let caveponyAvailable = false;
let caveponyPreferenceSaving = false;
const CAVEPONY_MODES = {
  lite: true,
  full: true,
  ultra: true,
  pony: true,
  canterlot: true,
  'tony-soprano': true,
};

function liveEpoch(threadId) {
  return _liveEpochByThread.get(threadId) || 0;
}

function bumpLiveEpoch(threadId) {
  if (!threadId) return;
  _liveEpochByThread.set(threadId, liveEpoch(threadId) + 1);
}

// --- Frame-coalesced rendering state ---
let _streamBuffer = '';
let _streamParts = [];
let _streamRenderFrame = null;
let _streamingMessage = null;
let _streamingThreadId = null;
const _streamSnapshots = new Map();
// Per-thread counter bumped whenever an event ends or starts the foreground
// turn (reply rendered, terminal status, stream gap, terminal recovery, error,
// new send). History from before the bump cannot decide current progress
// (WI#1216).
const _liveEpochByThread = new Map();
let _chatScrollFrame = null;
let _chatAutoScroll = true;
let _chatScrollForced = false;

// --- Connection Status Banner State ---
let _connectionLostTimer = null;
let _connectionLostAt = null;
let _reconnectAttempts = 0;

// --- Send Cooldown State ---
let _sendCooldown = false;

// --- Slash Commands ---

const SLASH_COMMANDS = [
  { cmd: '/status',     desc: 'Show all jobs, or /status <id> for one job' },
  { cmd: '/list',       desc: 'List all jobs' },
  { cmd: '/cancel',     desc: '/cancel <job-id> — cancel a running job' },
  { cmd: '/undo',       desc: 'Revert the last turn' },
  { cmd: '/redo',       desc: 'Re-apply an undone turn' },
  { cmd: '/compact',    desc: 'Compress the context window' },
  { cmd: '/clear',      desc: 'Clear thread and start fresh' },
  { cmd: '/interrupt',  desc: 'Stop the current turn' },
  { cmd: '/heartbeat',  desc: 'Trigger manual heartbeat check' },
  { cmd: '/summarize',  desc: 'Summarize the current thread' },
  { cmd: '/suggest',    desc: 'Suggest next steps' },
  { cmd: '/help',       desc: 'Show help' },
  { cmd: '/version',    desc: 'Show version info' },
  { cmd: '/tools',      desc: 'List available tools' },
  { cmd: '/skills',     desc: 'List installed skills' },
  { cmd: '/cavepony',   desc: 'Use Cavepony for this turn' },
  { cmd: '/normal',     desc: 'Bypass Cavepony for this turn' },
  { cmd: '/model',      desc: 'Show or switch the LLM model' },
  { cmd: '/thread new', desc: 'Create a new conversation thread' },
];

let _slashSelected = -1;
let _slashMatches = [];

// --- Tool Activity State ---
let _activeGroup = null;
let _activeToolCards = {};
let _activityThinking = null;
let _activityReasoning = null;
let _activityReasoningDecisions = new Map();
const LIVE_WORK_MAX_CHARS = 12000;

// --- Auth ---

function authenticate() {
  PromptEditor.reset();
  token = document.getElementById('token-input').value.trim();
  _authExpired = false; // allow a future expiry to trigger the auth screen again
  if (!token) {
    document.getElementById('auth-error').textContent = I18n.t('auth.errorRequired');
    return;
  }

  // Loading state for Connect button
  const connectBtn = document.getElementById('auth-connect-btn');
  if (connectBtn) {
    connectBtn.disabled = true;
    connectBtn.textContent = 'Connecting...';
  }

  // Test the token against the health-ish endpoint (chat/threads requires auth)
  apiFetch('/api/chat/threads')
    .then(() => {
      sessionStorage.setItem('lunarwing_token', token);
      const authScreen = document.getElementById('auth-screen');
      const app = document.getElementById('app');
      // Cross-fade: fade out auth screen, then show app
      if (authScreen) authScreen.style.opacity = '0';
      // Show app container (invisible — opacity:0 in CSS) so layout computes
      app.style.display = 'flex';
      // Position tab indicator instantly (no transition) before fade-in
      const indicator = document.getElementById('tab-indicator');
      if (indicator) indicator.style.transition = 'none';
      updateTabIndicator();
      // Force layout so the instant position is applied, then restore transition
      if (indicator) {
        void indicator.offsetLeft;
        indicator.style.transition = '';
      }
      // Now fade in
      app.classList.add('visible');
      // Hide auth screen after fade-out transition completes
      setTimeout(() => { if (authScreen) authScreen.style.display = 'none'; }, 300);
      // Strip token and log_level from URL so they're not visible in the address bar
      const cleaned = new URL(window.location);
      const urlLogLevel = cleaned.searchParams.get('log_level');
      cleaned.searchParams.delete('token');
      cleaned.searchParams.delete('log_level');
      window.history.replaceState({}, '', cleaned.pathname + cleaned.search);
      connectSSE();
      connectLogSSE();
      startGatewayStatusPolling();
      checkTeeStatus();
      loadThreads();
      loadCaveponyMode();
      // Apply URL log_level param if present, otherwise just sync the dropdown
      if (urlLogLevel) {
        setServerLogLevel(urlLogLevel);
      } else {
        loadServerLogLevel();
      }
    })
    .catch(() => {
      sessionStorage.removeItem('lunarwing_token');
      document.getElementById('auth-screen').style.display = '';
      document.getElementById('auth-screen').style.opacity = '';
      document.getElementById('app').style.display = 'none';
      document.getElementById('auth-error').textContent = I18n.t('auth.errorInvalid');
      // Reset Connect button on error
      if (connectBtn) {
        connectBtn.disabled = false;
        connectBtn.textContent = 'Connect';
      }
    });
}

document.getElementById('token-input').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') authenticate();
});

// Note: main event listener registration is at the bottom of this file (search
// "Event Listener Registration"). Do NOT add duplicate listeners here.

// Auto-authenticate from URL param or saved session
(function autoAuth() {
  const params = new URLSearchParams(window.location.search);
  const urlToken = params.get('token');
  if (urlToken) {
    document.getElementById('token-input').value = urlToken;
    authenticate();
    return;
  }
  const saved = sessionStorage.getItem('lunarwing_token');
  if (saved) {
    document.getElementById('token-input').value = saved;
    // Hide auth screen immediately to prevent flash, authenticate() will
    // restore it if the token turns out to be invalid.
    document.getElementById('auth-screen').style.display = 'none';
    document.getElementById('app').style.display = 'flex';
    authenticate();
  }
})();

// --- API helper ---

// M7: a revoked/rotated token used to leave the UI in an infinite reconnect
// loop. Route any 401/403 back to the auth screen exactly once.
let _authExpired = false;

function handleAuthExpiry() {
  if (_authExpired) return;
  _authExpired = true;
  PromptEditor.reset();
  sessionStorage.removeItem('lunarwing_token');
  token = '';
  _pendingGateRequestSequence++;
  _pendingGateRevision++;
  _pendingGates.clear();
  _resolvedGateRequests.clear();
  if (_pendingGateRetryTimer) { clearTimeout(_pendingGateRetryTimer); _pendingGateRetryTimer = null; }
  if (eventSource) { eventSource.close(); eventSource = null; }
  clearJobActivity();
  if (logEventSource) { logEventSource.close(); logEventSource = null; }
  if (gatewayStatusInterval) { clearInterval(gatewayStatusInterval); gatewayStatusInterval = null; }
  stopPairingPoll();
  if (_connectionLostTimer) { clearTimeout(_connectionLostTimer); _connectionLostTimer = null; }
  const banner = document.getElementById('connection-banner');
  if (banner) banner.remove();
  const app = document.getElementById('app');
  if (app) {
    app.classList.remove('visible');
    app.style.display = 'none';
  }
  const authScreen = document.getElementById('auth-screen');
  if (authScreen) {
    authScreen.style.display = '';
    authScreen.style.opacity = '';
  }
  const errEl = document.getElementById('auth-error');
  if (errEl) errEl.textContent = I18n.t('auth.sessionExpired');
}

function apiFetch(path, options) {
  const opts = options || {};
  opts.headers = opts.headers || {};
  opts.headers['Authorization'] = 'Bearer ' + token;
  if (opts.body && typeof opts.body === 'object') {
    opts.headers['Content-Type'] = 'application/json';
    opts.body = JSON.stringify(opts.body);
  }
  return fetch(path, opts).then((res) => {
    if (res.status === 401 || res.status === 403) {
      handleAuthExpiry();
    }
    if (!res.ok) {
      return res.text().then(function(body) {
        const err = new Error(body || (res.status + ' ' + res.statusText));
        err.status = res.status;
        throw err;
      });
    }
    if (res.status === 204) return null;
    return res.json();
  });
}

function normalizeCaveponyMode(mode) {
  return typeof mode === 'string' && CAVEPONY_MODES[mode] ? mode : '';
}

function applyCaveponyMode(mode) {
  caveponyMode = normalizeCaveponyMode(mode);
  const select = document.getElementById('cavepony-mode-select');
  if (!select) return;
  select.value = caveponyMode;
  select.classList.toggle('active', caveponyMode !== '');
}

function applyCaveponyAvailability(available) {
  caveponyAvailable = available;
  const select = document.getElementById('cavepony-mode-select');
  const status = document.getElementById('cavepony-mode-status');
  if (!select) return;
  select.disabled = !available || caveponyPreferenceSaving;
  select.classList.toggle('unavailable', !available);
  select.title = available ? '' : I18n.t('chat.caveponyUnavailable');
  if (status) {
    status.textContent = caveponyPreferenceSaving
      ? I18n.t('chat.caveponySaving')
      : available ? '' : I18n.t('chat.caveponyUnavailable');
    status.hidden = available && !caveponyPreferenceSaving;
  }
}

function refreshCaveponyAvailabilityText() {
  applyCaveponyAvailability(caveponyAvailable);
}

function loadCaveponyMode() {
  const select = document.getElementById('cavepony-mode-select');
  if (!select) return;
  select.disabled = true;
  const settingRequest = apiFetch('/api/settings/' + encodeURIComponent('skills.cavepony_mode'))
    .catch((err) => {
      if (err.status === 404) return null;
      throw err;
    });
  const availabilityRequest = Promise.all([
    apiFetch('/api/gateway/status'),
    apiFetch('/api/skills'),
  ]).then((results) => {
    const status = results[0] || {};
    const skills = results[1] && results[1].skills ? results[1].skills : [];
    const cavepony = skills.find((skill) => skill.name === 'cavepony' && skill.bundled === true);
    return Boolean(
      cavepony
      && status.skills_enabled
      && status.skills_max_active > 0
      && status.skills_max_context_tokens >= cavepony.max_context_tokens
    );
  }).catch((err) => {
    console.warn('Could not determine Cavepony availability:', err);
    return false;
  });
  Promise.all([settingRequest, availabilityRequest])
    .then((results) => {
      const setting = results[0];
      applyCaveponyMode(setting && setting.value);
      applyCaveponyAvailability(results[1]);
    })
    .catch((err) => {
      console.warn('Could not load Cavepony preference:', err);
      applyCaveponyMode('');
      applyCaveponyAvailability(false);
    });
}

function saveCaveponyMode(requestedMode) {
  if (!caveponyAvailable || caveponyPreferenceSaving) return;
  const select = document.getElementById('cavepony-mode-select');
  const sendBtn = document.getElementById('send-btn');
  const previousMode = caveponyMode;
  const nextMode = normalizeCaveponyMode(requestedMode);
  applyCaveponyMode(nextMode);
  caveponyPreferenceSaving = true;
  select.disabled = true;
  if (sendBtn) sendBtn.disabled = true;
  const status = document.getElementById('cavepony-mode-status');
  if (status) {
    status.textContent = I18n.t('chat.caveponySaving');
    status.hidden = false;
  }

  const options = nextMode
    ? { method: 'PUT', body: { value: nextMode } }
    : { method: 'DELETE' };
  apiFetch('/api/settings/' + encodeURIComponent('skills.cavepony_mode'), options)
    .then(() => showToast(I18n.t('chat.caveponySaved'), 'success'))
    .catch((err) => {
      applyCaveponyMode(previousMode);
      showToast(I18n.t('chat.caveponySaveFailed', { message: err.message }), 'error');
    })
    .finally(() => {
      caveponyPreferenceSaving = false;
      applyCaveponyAvailability(caveponyAvailable);
      if (sendBtn && !currentThreadIsReadOnly && !authFlowPending && !_sendCooldown) {
        sendBtn.disabled = false;
      }
    });
}

// --- Restart Feature ---

let isRestarting = false; // Track if we're currently restarting
let restartEnabled = false; // Track if restart is available in this deployment
// M8: watchdog that swaps the restart loader to an error state (with an
// escape hatch) when the process does not come back in time.
const RESTART_WATCHDOG_MS = 90000;
let _restartWatchdog = null;

function showRestartLoader() {
  const loaderEl = document.getElementById('restart-loader');
  document.getElementById('restart-loader-progress').style.display = '';
  document.getElementById('restart-loader-error').style.display = 'none';
  loaderEl.style.display = 'flex';
  if (_restartWatchdog) clearTimeout(_restartWatchdog);
  _restartWatchdog = setTimeout(() => {
    _restartWatchdog = null;
    document.getElementById('restart-loader-progress').style.display = 'none';
    document.getElementById('restart-loader-error').style.display = '';
  }, RESTART_WATCHDOG_MS);
}

function hideRestartLoader(keepWatchdog) {
  if (!keepWatchdog && _restartWatchdog) {
    clearTimeout(_restartWatchdog);
    _restartWatchdog = null;
  }
  const loaderEl = document.getElementById('restart-loader');
  if (loaderEl) loaderEl.style.display = 'none';
}

function dismissRestartLoader() {
  hideRestartLoader();
  isRestarting = false;
  const restartBtn = document.getElementById('restart-btn');
  const restartIcon = document.getElementById('restart-icon');
  if (restartBtn) restartBtn.disabled = false;
  if (restartIcon) restartIcon.classList.remove('spinning');
}

function triggerRestart() {
  if (!currentThreadId) {
    showToast(I18n.t('error.startConversation'), 'error');
    return;
  }

  // Show the confirmation modal
  const confirmModal = document.getElementById('restart-confirm-modal');
  confirmModal.style.display = 'flex';
}

function confirmRestart() {
  if (!currentThreadId) {
    showToast(I18n.t('error.startConversation'), 'error');
    return;
  }

  // Hide confirmation modal
  const confirmModal = document.getElementById('restart-confirm-modal');
  confirmModal.style.display = 'none';

  const restartBtn = document.getElementById('restart-btn');
  const restartIcon = document.getElementById('restart-icon');

  // Mark as restarting
  isRestarting = true;
  restartBtn.disabled = true;
  if (restartIcon) restartIcon.classList.add('spinning');

  // Show progress modal (with watchdog escape hatch)
  showRestartLoader();

  // Send restart command via chat
  apiFetch('/api/chat/send', {
    method: 'POST',
    body: {
      content: '/restart',
      thread_id: currentThreadId,
      timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
    },
  })
    .catch((err) => {
      console.error('[confirmRestart] Restart request failed:', err);
      addMessage('system', I18n.t('error.restartFailed', { message: err.message }));
      dismissRestartLoader();
    });
}

function cancelRestart() {
  const confirmModal = document.getElementById('restart-confirm-modal');
  confirmModal.style.display = 'none';
}

function tryShowRestartModal() {
  // Defensive callback for when restart is detected in messages.
  if (!isRestarting) {
    isRestarting = true;
    const restartBtn = document.getElementById('restart-btn');
    const restartIcon = document.getElementById('restart-icon');
    restartBtn.disabled = true;
    if (restartIcon) restartIcon.classList.add('spinning');

    // Show progress modal (with watchdog escape hatch)
    showRestartLoader();
  }
}

function updateRestartButtonVisibility() {
  const restartBtn = document.getElementById('restart-btn');
  if (restartBtn) {
    restartBtn.style.display = restartEnabled ? 'block' : 'none';
  }
}

// --- SSE ---

function connectSSE() {
  if (eventSource) eventSource.close();
  if (!hasActiveStreamForThread(currentThreadId)) {
    if (_streamingThreadId) stashStreamingState();
    else resetStreamingState();
  }

  eventSource = new EventSource('/api/chat/events?token=' + encodeURIComponent(token));

  eventSource.onopen = () => {
    document.getElementById('sse-dot').classList.remove('disconnected');
    document.getElementById('mobile-status-dot').classList.remove('disconnected');
    document.getElementById('sse-status').textContent = I18n.t('status.connected');
    _reconnectAttempts = 0;

    // Dismiss connection-lost banner and show reconnected flash
    if (_connectionLostTimer) {
      clearTimeout(_connectionLostTimer);
      _connectionLostTimer = null;
    }
    const lostBanner = document.getElementById('connection-banner');
    if (lostBanner) {
      lostBanner.textContent = I18n.t('status.reconnected');
      lostBanner.className = 'connection-banner connection-banner-success';
      setTimeout(() => { lostBanner.remove(); }, 2000);
      _connectionLostAt = null;
    }

    // If we were restarting, close the modal and reset button now that server is back
    if (isRestarting) {
      dismissRestartLoader();
    }

    if (sseHasConnectedBefore && currentThreadId) {
      finalizeActivityGroup();
      // Reconcile events missed during disconnect. loadHistory() snapshots and
      // restores any response still streaming for this thread.
      loadHistory();
    }
    loadPendingGates();
    sseHasConnectedBefore = true;
    window.LunarMascot?.onAgentEvent?.('open', {});
  };

  eventSource.onerror = () => {
    _reconnectAttempts++;
    document.getElementById('sse-dot').classList.add('disconnected');
    document.getElementById('mobile-status-dot').classList.add('disconnected');
    document.getElementById('sse-status').textContent = I18n.t('status.reconnecting');

    // M7: EventSource retries forever on any error, including 401s.
    // Probe once per disconnect streak so an expired token routes back
    // to the auth screen instead of an endless reconnect loop.
    if (_reconnectAttempts === 2) {
      apiFetch('/api/chat/threads').catch(() => {});
    }

    // Update existing banner with attempt count
    const existingBanner = document.getElementById('connection-banner');
    if (existingBanner && existingBanner.classList.contains('connection-banner-warning')) {
      existingBanner.textContent = I18n.t('status.connectionLost', { attempt: _reconnectAttempts });
    }

    // Start connection-lost banner timer (3s delay)
    if (!_connectionLostTimer && !existingBanner) {
      _connectionLostAt = _connectionLostAt || Date.now();
      _connectionLostTimer = setTimeout(() => {
        _connectionLostTimer = null;
        // Only show if still disconnected
        const dot = document.getElementById('sse-dot');
        if (dot?.classList.contains('disconnected')) {
          showConnectionBanner(I18n.t('status.connectionLost', { attempt: _reconnectAttempts }), 'warning');
        }
      }, 3000);
    }
  };

  eventSource.addEventListener('response', (e) => {
    const data = JSON.parse(e.data);
    // Emoting mascot: play the emotes parsed server-side from this reply.
    window.LunarMascot?.onAgentEvent?.('response', { emotes: data.emotes || [] });
    const independent = isIndependentReplyEvent(data);
    // Mission thread IDs describe the origin, not the Assistant inbox where
    // the notice is persisted. Use the destination for display and overlays.
    const threadId = independent ? (data.conversation_id || data.thread_id) : data.thread_id;
    const liveNotice = independent && threadId ? rememberLiveNotice(threadId, data) : null;
    if (independent && threadId && !liveNotice) return;
    if (!independent && threadId) {
      markResponseRendered(threadId);
      bumpLiveEpoch(threadId);
      _pendingClientTurnByThread.delete(threadId);
    }
    if (!isCurrentThread(threadId)) {
      if (!independent) clearStreamingSnapshot(threadId);
      if (threadId) {
        unreadThreads.set(threadId, (unreadThreads.get(threadId) || 0) + 1);
        debouncedLoadThreads();
      }
      return;
    }

    // A notice is an independent event (WI#1210): it ends no turn, so the live
    // work of a question that is still running must survive it.
    if (!independent) {
      finishStreamingWork(threadId);
      finalizeActivityGroup();
    }
    // A fresh page may already have rendered this reply (history is written
    // before the reply is delivered); render it once.
    if (!consumePageSettledReply(threadId, data)) {
      const rendered = addMessage('assistant', data.content);
      if (liveNotice) liveNotice.element = rendered;
    }
    enableChatInput();
    // Refresh thread list so new titles appear after first message
    debouncedLoadThreads();

    // Show restart modal if the response indicates restart was initiated
    if (data.content && data.content.toLowerCase().includes('restart initiated')) {
      setTimeout(() => tryShowRestartModal(), 500);
    }
  });

  eventSource.addEventListener('thinking', (e) => {
    const data = JSON.parse(e.data);
    window.LunarMascot?.onAgentEvent?.('working', {});
    if (!isCurrentThread(data.thread_id)) {
      if (data.thread_id) debouncedLoadThreads();
      return;
    }
    clearSuggestionChips();
    showActivityThinking(data.message);
  });

  eventSource.addEventListener('reasoning_update', (e) => {
    const data = JSON.parse(e.data);
    if (!isCurrentThread(data.thread_id)) return;
    showActivityReasoning(data.narrative, data.decisions || []);
  });

  eventSource.addEventListener('suggestions', (e) => {
    const data = JSON.parse(e.data);
    if (!isCurrentThread(data.thread_id)) return;
    if (data.suggestions && data.suggestions.length > 0) {
      showSuggestionChips(data.suggestions);
    }
  });

  eventSource.addEventListener('tool_started', (e) => {
    const data = JSON.parse(e.data);
    window.LunarMascot?.onAgentEvent?.('working', {});
    if (!isCurrentThread(data.thread_id)) return;
    addToolCard(data.name);
  });

  eventSource.addEventListener('tool_completed', (e) => {
    const data = JSON.parse(e.data);
    if (!isCurrentThread(data.thread_id)) return;
    completeToolCard(data.name, data.success, data.error, data.parameters);

    // Show restart modal only when the restart tool succeeds
    if (data.name.toLowerCase() === 'restart' && data.success) {
      setTimeout(() => tryShowRestartModal(), 500);
    }
  });

  eventSource.addEventListener('tool_result', (e) => {
    const data = JSON.parse(e.data);
    if (!isCurrentThread(data.thread_id)) return;
    setToolCardOutput(data.name, data.preview);
  });

  eventSource.addEventListener('stream_chunk', (e) => {
    const data = JSON.parse(e.data);
    window.LunarMascot?.onAgentEvent?.('working', {});
    if (data.thread_id) _responseRenderedAt.delete(data.thread_id);
    if (!isCurrentThread(data.thread_id)) return;
    getOrCreateStreamingMessage(data.thread_id);
    _streamBuffer += data.content || '';
    scheduleStreamRender();
  });

  eventSource.addEventListener('stream_gap', () => {
    if (currentThreadId) {
      _responseRenderedAt.delete(currentThreadId);
      bumpLiveEpoch(currentThreadId);
      clearStreamingSnapshot(currentThreadId);
      loadHistory();
    }
    loadPendingGates();
    debouncedLoadThreads();
  });

  eventSource.addEventListener('status', (e) => {
    const data = JSON.parse(e.data);
    if (!isCurrentThread(data.thread_id)) {
      if (data.message === 'Done' || data.message === 'Awaiting approval' || data.message === 'Rejected') {
        bumpLiveEpoch(data.thread_id);
        clearStreamingSnapshot(data.thread_id);
        _pendingClientTurnByThread.delete(data.thread_id);
      }
      if (data.thread_id) debouncedLoadThreads();
      return;
    }
    // "Done", "Awaiting approval", and "Rejected" are terminal signals from
    // the agent: the agentic loop finished, so re-enable input as a safety net
    // in case the response SSE event is empty or lost.
    // Status text is not displayed — inline activity cards handle visual feedback.
    if (data.message === 'Done' || data.message === 'Awaiting approval' || data.message === 'Rejected') {
      const isTerminal = data.message === 'Done' || data.message === 'Rejected';
      // A page still in flight describes the turn this status just ended.
      bumpLiveEpoch(data.thread_id);
      finishStreamingWork(data.thread_id);
      finalizeActivityGroup();
      enableChatInput();
      if (isTerminal && data.thread_id) {
        // Done normally precedes the final response, and Rejected means the
        // response was suppressed (no assistant row to render). Stream chunks
        // are live work, not proof that the authoritative response arrived, so
        // reconcile after the grace period when no response rendered.
        setTimeout(() => {
          if (isCurrentThread(data.thread_id) && !didRenderResponse(data.thread_id)) {
            loadHistory();
          }
        }, 1500);
      }
    }
  });

  eventSource.addEventListener('turn_recovery', (e) => {
    const data = JSON.parse(e.data);
    if (!isCurrentThread(data.thread_id)) return;
    showActivityThinking(data.failure_kind + ': ' + data.message);
    if (data.recovery_state === 'failed') {
      bumpLiveEpoch(data.thread_id);
      _pendingClientTurnByThread.delete(data.thread_id);
      finishStreamingWork(data.thread_id);
      finalizeActivityGroup();
      addMessage('system', data.failure_kind + ': ' + data.message);
      enableChatInput();
    }
  });

  eventSource.addEventListener('job_started', (e) => {
    const data = JSON.parse(e.data);
    showJobCard(data);
  });

  eventSource.addEventListener('approval_needed', (e) => {
    const data = JSON.parse(e.data);
    rememberPendingGate({ ...data, resume_kind: { Approval: { allow_always: data.allow_always } } });
    const hasThread = !!data.thread_id;
    const forCurrentThread = !hasThread || isCurrentThread(data.thread_id);

    if (forCurrentThread) {
      showApproval(data);
    } else {
      // Keep thread list fresh when approval is requested in a background thread.
      unreadThreads.set(data.thread_id, (unreadThreads.get(data.thread_id) || 0) + 1);
      debouncedLoadThreads();
    }

    // Extension setup flows can surface approvals from any settings subtab.
    if (currentTab === 'settings') refreshCurrentSettingsTab();
  });

  eventSource.addEventListener('auth_required', (e) => {
    handleAuthRequired(JSON.parse(e.data));
  });

  eventSource.addEventListener('gate_required', (e) => {
    rememberPendingGate(JSON.parse(e.data));
    // The companion approval_needed/auth_required event owns live rendering.
  });

  eventSource.addEventListener('gate_resolved', (e) => {
    forgetPendingGate(JSON.parse(e.data).request_id);
  });

  eventSource.addEventListener('auth_completed', (e) => {
    const data = JSON.parse(e.data);
    handleAuthCompleted(data);
  });

  eventSource.addEventListener('extension_status', (e) => {
    if (currentTab === 'settings') refreshCurrentSettingsTab();
  });

  eventSource.addEventListener('image_generated', (e) => {
    const data = JSON.parse(e.data);
    if (!isCurrentThread(data.thread_id)) return;
    addGeneratedImage(data.data_url, data.path);
  });

  eventSource.addEventListener('error', (e) => {
    if (e.data) {
      const data = JSON.parse(e.data);
      window.LunarMascot?.onAgentEvent?.('error', {});
      if (data.thread_id) {
        bumpLiveEpoch(data.thread_id);
        _pendingClientTurnByThread.delete(data.thread_id);
      }
      if (!isCurrentThread(data.thread_id)) {
        clearStreamingSnapshot(data.thread_id);
        return;
      }
      finishStreamingWork(data.thread_id);
      finalizeActivityGroup();
      addMessage('system', 'Error: ' + data.message);
      enableChatInput();
    }
  });

  eventSource.addEventListener('turn_cost', (e) => {
    const event = JSON.parse(e.data);
    if (!isCurrentThread(event.thread_id)) return;
    // Add cost badge below last assistant message
    const messages = document.querySelectorAll('.message.assistant');
    const lastMsg = messages[messages.length - 1];
    const tokens = (event.input_tokens || 0) + (event.output_tokens || 0);
    if (lastMsg && tokens > 0) {
      const badge = document.createElement('div');
      badge.className = 'turn-cost-badge';
      const cost = event.cost_usd ? ' \u00b7 ' + event.cost_usd : '';
      badge.textContent = tokens.toLocaleString() + ' tokens' + cost;
      lastMsg.appendChild(badge);
    }
  });

  // Job event listeners (activity stream for all sandbox jobs)
  const jobEventTypes = [
    'job_message', 'job_tool_use', 'job_tool_result',
    'job_status', 'job_result'
  ];
  for (const evtType of jobEventTypes) {
    eventSource.addEventListener(evtType, (e) => {
      const data = JSON.parse(e.data);
      const jobId = data.job_id;
      if (!jobId) return;
      if (!jobEvents.has(jobId)) jobEvents.set(jobId, []);
      const events = jobEvents.get(jobId);
      jobEventSeq += 1;
      events.push({ type: evtType, data: data, ts: Date.now(), seq: jobEventSeq });
      // Cap per-job events to prevent memory leak
      while (events.length > JOB_EVENTS_CAP) events.shift();
      // If the Activity tab is currently visible for this job, refresh it
      refreshActivityTab(jobId);
      // Auto-refresh job list when on jobs tab (debounced)
      if ((evtType === 'job_result' || evtType === 'job_status') && currentTab === 'jobs' && !currentJobId) {
        clearTimeout(jobListRefreshTimer);
        jobListRefreshTimer = setTimeout(loadJobs, 200);
      }
      // Clean up finished job events after a viewing window
      if (evtType === 'job_result' || jobEventsCleanupTimers.has(jobId)) {
        scheduleJobEventsCleanup(jobId);
      }
    });
  }
}

// Check if an SSE event belongs to the currently viewed thread.
// Events without a thread_id are dropped (prevents notification leaking).
function isCurrentThread(threadId) {
  if (!threadId) return false;
  if (!currentThreadId) return true;
  return threadId === currentThreadId;
}

// --- Suggestion Chips ---

function showSuggestionChips(suggestions) {
  // Clear previous chips/ghost without restoring placeholder (we'll set it below)
  _ghostSuggestion = '';
  const container = document.getElementById('suggestion-chips');
  container.innerHTML = '';
  const ghost = document.getElementById('ghost-text');
  ghost.style.display = 'none';
  const wrapper = document.querySelector('.chat-input-wrapper');
  if (wrapper) wrapper.classList.remove('has-ghost');

  _ghostSuggestion = suggestions[0] || '';
  const input = document.getElementById('chat-input');
  suggestions.forEach(text => {
    const chip = document.createElement('button');
    chip.className = 'suggestion-chip';
    chip.textContent = text;
    chip.addEventListener('click', () => {
      input.value = text;
      clearSuggestionChips();
      autoResizeTextarea(input);
      input.focus();
      sendMessage();
    });
    container.appendChild(chip);
  });
  container.style.display = 'flex';
  // Show first suggestion as ghost text in the input so user knows Tab works
  if (_ghostSuggestion && input.value === '') {
    ghost.textContent = _ghostSuggestion;
    ghost.style.display = 'block';
    input.closest('.chat-input-wrapper').classList.add('has-ghost');
  }
}

function clearSuggestionChips() {
  _ghostSuggestion = '';
  const container = document.getElementById('suggestion-chips');
  if (container) {
    container.innerHTML = '';
    container.style.display = 'none';
  }
  const ghost = document.getElementById('ghost-text');
  if (ghost) ghost.style.display = 'none';
  const wrapper = document.querySelector('.chat-input-wrapper');
  if (wrapper) wrapper.classList.remove('has-ghost');
}

// --- Chat ---

function sendMessage() {
  if (caveponyPreferenceSaving) {
    showToast(I18n.t('chat.caveponySaving'), 'info');
    return;
  }
  clearSuggestionChips();
  removeWelcomeCard();
  const input = document.getElementById('chat-input');
  if (authFlowPending) {
    showToast('Complete the auth step before sending chat messages.', 'info');
    const tokenField = document.querySelector('.auth-card .auth-token-input input');
    if (tokenField) tokenField.focus();
    return;
  }
  if (!currentThreadId) {
    console.warn('sendMessage: no thread selected, ignoring');
    return;
  }
  if (_sendCooldown) return;
  const content = input.value.trim();
  if (!content && stagedImages.length === 0) return;

  _responseRenderedAt.delete(currentThreadId);
  // A new turn supersedes whatever an in-flight page was fetched for.
  bumpLiveEpoch(currentThreadId);
  _pageSettledReply = null;
  _chatAutoScroll = true;
  const userMsg = addMessage('user', content || '(images attached)');
  input.value = '';
  autoResizeTextarea(input);
  input.focus();

  // The client's own id for this turn. The gateway echoes it on every event
  // the message causes, which tells a turn's reply from an independent notice.
  const clientTurnId = nextClientTurnId();
  _pendingClientTurnByThread.set(currentThreadId, {
    clientTurnId,
    content,
    sentAt: Date.now(),
    previousQuestion: _foregroundQuestionByThread.get(currentThreadId),
  });

  const body = {
    content,
    thread_id: currentThreadId || undefined,
    timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
    client_turn_id: clientTurnId,
  };
  if (stagedImages.length > 0) {
    body.images = stagedImages.map(img => ({ media_type: img.media_type, data: img.data }));
    stagedImages = [];
    renderImagePreviews();
  }

  sendChatPayload(body, userMsg);
}

// `^[A-Za-z0-9_-]{1,64}$`, the gateway's client-turn-id contract.
function nextClientTurnId() {
  const random = Math.random().toString(36).slice(2, 10);
  return 't' + Date.now().toString(36) + random;
}

// The server refused the payload itself: an image it does not accept
// (422), images over the size limits (413), or a malformed field (400).
// Sending the same body again fails the same way, so these get no Retry.
function isRefusedPayload(status) {
  return status === 400 || status === 413 || status === 415 || status === 422;
}

// The refusal reason is the server's plain-text body (apiFetch puts it in
// err.message); keep the toast to a readable length.
function refusalReason(err) {
  const reason = String((err && err.message) || '').trim();
  return reason.length > 300 ? reason.slice(0, 300) + '…' : reason;
}

// Hand a refused message back to the composer so the user can drop the
// image the server named and send again. The text comes back only into an
// empty input, the images only into free staging slots, and nothing comes
// back once the user has switched to another thread.
function restoreRefusedDraft(body) {
  if (body.thread_id && body.thread_id !== currentThreadId) return;
  const input = document.getElementById('chat-input');
  if (input && !input.value && body.content) {
    input.value = body.content;
    autoResizeTextarea(input);
  }
  const images = Array.isArray(body.images) ? body.images : [];
  images.forEach((img) => {
    if (stagedImages.length + _pendingImageReads >= MAX_STAGED_IMAGES) return;
    stagedImages.push({
      media_type: img.media_type,
      data: img.data,
      dataUrl: 'data:' + img.media_type + ';base64,' + img.data,
      bytes: Math.floor((img.data.length * 3) / 4),
    });
  });
  if (images.length > 0) renderImagePreviews();
}

function sendChatPayload(body, userMsg) {
  apiFetch('/api/chat/send', {
    method: 'POST',
    body: body,
  }).catch((err) => {
    // This turn never started, so its client-turn bookkeeping is void.
    if (body.client_turn_id && body.thread_id) {
      const pending = _pendingClientTurnByThread.get(body.thread_id);
      if (pending?.clientTurnId === body.client_turn_id) {
        _pendingClientTurnByThread.delete(body.thread_id);
      }
    }
    // Handle rate limiting (429)
    if (err.status === 429) {
      showToast(I18n.t('chat.rateLimited'), 'error');
      _sendCooldown = true;
      const sendBtn = document.getElementById('send-btn');
      if (sendBtn) sendBtn.disabled = true;
      setTimeout(() => {
        _sendCooldown = false;
        if (sendBtn) sendBtn.disabled = false;
      }, 2000);
    }
    if (isRefusedPayload(err.status)) {
      showToast(I18n.t('chat.sendRefused', { reason: refusalReason(err) }), 'error');
      if (userMsg) {
        userMsg.classList.add('send-failed');
        userMsg.style.borderStyle = 'dashed';
      }
      restoreRefusedDraft(body);
      return;
    }
    // Keep the user message in DOM, add a retry link. M10: the retry
    // resubmits the original payload, including any image attachments.
    if (userMsg) {
      userMsg.classList.add('send-failed');
      userMsg.style.borderStyle = 'dashed';
      const retryLink = document.createElement('a');
      retryLink.className = 'retry-link';
      retryLink.href = '#';
      retryLink.textContent = I18n.t('chat.retry');
      retryLink.addEventListener('click', (e) => {
        e.preventDefault();
        retryLink.remove();
        userMsg.classList.remove('send-failed');
        userMsg.style.borderStyle = '';
        sendChatPayload(body, userMsg);
      });
      userMsg.appendChild(retryLink);
    }
  });
}

function enableChatInput() {
  if (currentThreadIsReadOnly || authFlowPending || caveponyPreferenceSaving) return;
  const input = document.getElementById('chat-input');
  const btn = document.getElementById('send-btn');
  if (input) {
    input.disabled = false;
  }
  if (btn) btn.disabled = false;
}

// --- Image Upload ---

function renderImagePreviews() {
  const strip = document.getElementById('image-preview-strip');
  strip.innerHTML = '';
  stagedImages.forEach((img, idx) => {
    const container = document.createElement('div');
    container.className = 'image-preview-container';

    const preview = document.createElement('img');
    preview.className = 'image-preview';
    preview.src = img.dataUrl;
    preview.alt = 'Attached image';

    const removeBtn = document.createElement('button');
    removeBtn.className = 'image-preview-remove';
    removeBtn.textContent = '\u00d7';
    removeBtn.addEventListener('click', () => {
      stagedImages.splice(idx, 1);
      renderImagePreviews();
    });

    container.appendChild(preview);
    container.appendChild(removeBtn);
    strip.appendChild(container);
  });
}

// The gateway's image limits (GATEWAY_CHAT_API.md, Images): at most 5
// images, 5 MiB each and 7 MiB in total, and only PNG, JPEG, GIF or WebP
// by their magic bytes. file.type is only the browser's guess, so the
// server can still refuse a file; sendChatPayload shows that refusal.
const MAX_IMAGE_SIZE_BYTES = 5 * 1024 * 1024; // 5 MB per image
const MAX_TOTAL_IMAGE_BYTES = 7 * 1024 * 1024; // 7 MB per message
const MAX_STAGED_IMAGES = 5;
const SUPPORTED_IMAGE_TYPES = ['image/png', 'image/jpeg', 'image/jpg', 'image/pjpeg', 'image/gif', 'image/webp'];
// Readers that have been started but not yet pushed into stagedImages.
// Counting them reserves slots so concurrent batches cannot exceed the
// staging limit (M11). Their sizes are reserved the same way.
let _pendingImageReads = 0;
let _pendingImageBytes = 0;

function stagedImageBytes() {
  return stagedImages.reduce((sum, img) => sum + (img.bytes || 0), 0) + _pendingImageBytes;
}

function handleImageFiles(files) {
  // Validate and slice synchronously: stagedImages only grows inside async
  // FileReader callbacks, so checking it per file in this loop would let a
  // multi-file selection overshoot MAX_STAGED_IMAGES.
  const available = MAX_STAGED_IMAGES - stagedImages.length - _pendingImageReads;
  let totalBytes = stagedImageBytes();
  const accepted = [];
  let rejectedType = 0;
  let rejectedSize = 0;
  let rejectedTotal = 0;
  let rejectedOverflow = 0;
  Array.from(files).forEach(file => {
    if (!file.type.startsWith('image/')) return;
    if (!SUPPORTED_IMAGE_TYPES.includes(file.type.toLowerCase())) {
      rejectedType++;
      return;
    }
    if (file.size > MAX_IMAGE_SIZE_BYTES) {
      rejectedSize++;
      return;
    }
    if (accepted.length >= available) {
      rejectedOverflow++;
      return;
    }
    if (totalBytes + file.size > MAX_TOTAL_IMAGE_BYTES) {
      rejectedTotal++;
      return;
    }
    totalBytes += file.size;
    accepted.push(file);
  });
  if (rejectedType > 0) {
    showToast(I18n.t('chat.imageUnsupported', { count: rejectedType }), 'error');
  }
  if (rejectedSize > 0) {
    showToast(I18n.t('chat.imageTooLarge', { count: rejectedSize }), 'error');
  }
  if (rejectedOverflow > 0) {
    showToast(I18n.t('chat.imageLimit', { max: MAX_STAGED_IMAGES }), 'error');
  }
  if (rejectedTotal > 0) {
    showToast(I18n.t('chat.imageTotalTooLarge', { count: rejectedTotal, max: MAX_TOTAL_IMAGE_BYTES / (1024 * 1024) }), 'error');
  }
  accepted.forEach(file => {
    _pendingImageReads++;
    _pendingImageBytes += file.size;
    const reader = new FileReader();
    reader.onload = function(e) {
      _pendingImageReads--;
      _pendingImageBytes -= file.size;
      const dataUrl = e.target.result;
      const commaIdx = dataUrl.indexOf(',');
      const meta = dataUrl.substring(0, commaIdx); // e.g. "data:image/png;base64"
      const base64 = dataUrl.substring(commaIdx + 1);
      const mediaType = meta.replace('data:', '').replace(';base64', '');
      stagedImages.push({ media_type: mediaType, data: base64, dataUrl: dataUrl, bytes: file.size });
      renderImagePreviews();
    };
    reader.onerror = function() {
      _pendingImageReads--;
      _pendingImageBytes -= file.size;
      showToast(I18n.t('chat.imageReadFailed'), 'error');
    };
    reader.readAsDataURL(file);
  });
}

document.getElementById('attach-btn').addEventListener('click', () => {
  document.getElementById('image-file-input').click();
});

document.getElementById('image-file-input').addEventListener('change', (e) => {
  handleImageFiles(e.target.files);
  e.target.value = '';
});

document.getElementById('chat-input').addEventListener('paste', (e) => {
  const items = (e.clipboardData || e.originalEvent.clipboardData).items;
  for (let i = 0; i < items.length; i++) {
    if (items[i].kind === 'file' && items[i].type.startsWith('image/')) {
      const file = items[i].getAsFile();
      if (file) handleImageFiles([file]);
    }
  }
});

const chatMessagesEl = document.getElementById('chat-messages');
chatMessagesEl.addEventListener('copy', (e) => {
  const selection = window.getSelection();
  if (!selection || selection.isCollapsed) return;
  const anchorNode = selection.anchorNode;
  const focusNode = selection.focusNode;
  if (!anchorNode || !focusNode) return;
  if (!chatMessagesEl.contains(anchorNode) || !chatMessagesEl.contains(focusNode)) return;
  const text = selection.toString();
  if (!text || !e.clipboardData) return;
  // Force plain-text clipboard output so dark-theme styling never leaks on paste.
  e.preventDefault();
  e.clipboardData.clearData();
  e.clipboardData.setData('text/plain', text);
});

function addGeneratedImage(dataUrl, path) {
  const container = document.getElementById('chat-messages');
  const card = document.createElement('div');
  card.className = 'generated-image-card';

  const img = document.createElement('img');
  img.className = 'generated-image';
  img.src = dataUrl;
  img.alt = 'Generated image';

  card.appendChild(img);

  if (path) {
    const pathLabel = document.createElement('div');
    pathLabel.className = 'generated-image-path';
    pathLabel.textContent = path;
    card.appendChild(pathLabel);
  }

  container.appendChild(card);
  scheduleChatScrollToBottom();
}

// --- Slash Autocomplete ---

function showSlashAutocomplete(matches) {
  const el = document.getElementById('slash-autocomplete');
  if (!el || matches.length === 0) { hideSlashAutocomplete(); return; }
  _slashMatches = matches;
  _slashSelected = -1;
  el.innerHTML = '';
  matches.forEach((item, i) => {
    const row = document.createElement('div');
    row.className = 'slash-ac-item';
    row.dataset.index = i;
    var cmdSpan = document.createElement('span');
    cmdSpan.className = 'slash-ac-cmd';
    cmdSpan.textContent = item.cmd;
    var descSpan = document.createElement('span');
    descSpan.className = 'slash-ac-desc';
    descSpan.textContent = item.desc;
    row.appendChild(cmdSpan);
    row.appendChild(descSpan);
    row.addEventListener('mousedown', (e) => {
      e.preventDefault(); // prevent blur
      selectSlashItem(item.cmd);
    });
    el.appendChild(row);
  });
  el.style.display = 'block';
}

function hideSlashAutocomplete() {
  const el = document.getElementById('slash-autocomplete');
  if (el) el.style.display = 'none';
  _slashSelected = -1;
  _slashMatches = [];
}

function selectSlashItem(cmd) {
  const input = document.getElementById('chat-input');
  input.value = cmd + ' ';
  input.focus();
  hideSlashAutocomplete();
  autoResizeTextarea(input);
}

function updateSlashHighlight() {
  const items = document.querySelectorAll('#slash-autocomplete .slash-ac-item');
  items.forEach((el, i) => el.classList.toggle('selected', i === _slashSelected));
  if (_slashSelected >= 0 && items[_slashSelected]) {
    items[_slashSelected].scrollIntoView({ block: 'nearest' });
  }
}

function filterSlashCommands(value) {
  if (!value.startsWith('/')) { hideSlashAutocomplete(); return; }
  // Only show autocomplete when the input is just a slash command prefix (no spaces except /thread new)
  const lower = value.toLowerCase();
  const matches = SLASH_COMMANDS.filter((c) => c.cmd.startsWith(lower));
  if (matches.length === 0 || (matches.length === 1 && matches[0].cmd === lower.trimEnd())) {
    hideSlashAutocomplete();
  } else {
    showSlashAutocomplete(matches);
  }
}

function sendApprovalAction(requestId, action) {
  apiFetch('/api/chat/approval', {
    method: 'POST',
    body: { request_id: requestId, action: action, thread_id: currentThreadId },
  }).catch((err) => {
    addMessage('system', 'Failed to send approval: ' + err.message);
  });

  // Disable buttons and show confirmation on the card
  const card = document.querySelector('.approval-card[data-request-id="' + requestId + '"]');
  if (card) {
    const buttons = card.querySelectorAll('.approval-actions button');
    buttons.forEach((btn) => {
      btn.disabled = true;
    });
    const actions = card.querySelector('.approval-actions');
    const label = document.createElement('span');
    label.className = 'approval-resolved';
    const labelText = action === 'approve' ? 'Approved' : action === 'always' ? 'Always approved' : 'Denied';
    label.textContent = labelText;
    actions.appendChild(label);
    // Remove the card after showing the confirmation briefly
    setTimeout(() => { card.remove(); }, 1500);
  }
}

function renderMarkdown(text) {
  if (typeof marked !== 'undefined' && typeof DOMPurify !== 'undefined') {
    // Escape raw HTML error pages instead of rendering them as markup.
    // Only triggers when the text *starts with* a doctype or <html> tag
    // (after optional whitespace), so normal messages that mention HTML
    // tags in prose or code fences are not affected.  See #263.
    if (/^\s*<!doctype\s/i.test(text) || /^\s*<html[\s>]/i.test(text)) {
      return escapeHtml(text);
    }
    let html = marked.parse(text);
    // Sanitize HTML output to prevent XSS from tool output or LLM responses.
    html = sanitizeRenderedHtml(html);
    // Inject copy buttons into <pre> blocks
    html = html.replace(/<pre>/g, '<pre class="code-block-wrapper"><button class="copy-btn" data-action="copy-code">Copy</button>');
    return html;
  }
  // Degraded mode (marked or DOMPurify failed to load): never inject
  // unsanitized HTML — show the message content as escaped plain text
  // with line breaks preserved instead of a blank or unformatted blob.
  return escapeHtml(text).replace(/\n/g, '<br>');
}

// Sanitize rendered HTML using DOMPurify to prevent XSS from tool output
// or prompt injection in LLM responses. DOMPurify is a DOM-based sanitizer
// that handles all known bypass vectors (SVG onload, newline-split event
// handlers, mutation XSS, etc.) unlike the regex approach it replaces.
function sanitizeRenderedHtml(html) {
  if (typeof DOMPurify !== 'undefined') {
    return DOMPurify.sanitize(html, {
      USE_PROFILES: { html: true },
      FORBID_TAGS: ['style', 'script'],
      FORBID_ATTR: ['style', 'onerror', 'onload']
    });
  }
  // DOMPurify not available — never return unsanitized HTML. Callers
  // (renderMarkdown) fall back to escaped plain text before reaching this.
  return '';
}

function copyCodeBlock(btn) {
  const pre = btn.parentElement;
  const code = pre.querySelector('code');
  const text = code ? code.textContent : pre.textContent;
  navigator.clipboard.writeText(text).then(() => {
    btn.textContent = I18n.t('btn.copied');
    setTimeout(() => { btn.textContent = I18n.t('btn.copy'); }, 1500);
  });
}

function copyMessage(btn) {
  const message = btn.closest('.message');
  if (!message) return;
  const text = message === _streamingMessage
    ? currentStreamingText()
    : message.getAttribute('data-copy-text')
      || message.getAttribute('data-raw')
      || message.textContent
      || '';
  navigator.clipboard.writeText(text).then(() => {
    btn.textContent = 'Copied';
    setTimeout(() => { btn.textContent = 'Copy'; }, 1200);
  }).catch(() => {
    btn.textContent = 'Failed';
    setTimeout(() => { btn.textContent = 'Copy'; }, 1200);
  });
}

let _lastMessageDate = null;

function maybeInsertTimeSeparator(container, timestamp) {
  const date = timestamp ? new Date(timestamp) : new Date();
  const dateStr = date.toDateString();
  if (_lastMessageDate === dateStr) return;
  _lastMessageDate = dateStr;

  const now = new Date();
  const today = now.toDateString();
  const yesterday = new Date(now.getTime() - 86400000).toDateString();

  let label;
  if (dateStr === today) label = 'Today';
  else if (dateStr === yesterday) label = 'Yesterday';
  else label = date.toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });

  const sep = document.createElement('div');
  sep.className = 'time-separator';
  sep.textContent = label;
  container.appendChild(sep);
}

function isChatNearBottom(container) {
  return container.scrollHeight - container.scrollTop - container.clientHeight <= 80;
}

function scheduleChatScrollToBottom(force) {
  if (force) _chatScrollForced = true;
  if (!force && !_chatAutoScroll) return;
  if (_chatScrollFrame !== null) return;
  _chatScrollFrame = requestAnimationFrame(() => {
    _chatScrollFrame = null;
    const container = document.getElementById('chat-messages');
    const shouldScroll = _chatScrollForced || _chatAutoScroll;
    _chatScrollForced = false;
    if (container && shouldScroll) {
      container.scrollTop = container.scrollHeight;
      _chatAutoScroll = true;
    }
  });
}

function addMessage(role, content) {
  const container = document.getElementById('chat-messages');
  maybeInsertTimeSeparator(container);
  const div = createMessageElement(role, content);
  container.appendChild(div);
  scheduleChatScrollToBottom();
  return div;
}

function resetStreamingState() {
  if (_streamRenderFrame !== null) {
    cancelAnimationFrame(_streamRenderFrame);
    _streamRenderFrame = null;
  }
  _streamBuffer = '';
  _streamParts = [];
  if (_streamingMessage) _streamingMessage.removeAttribute('data-streaming');
  _streamingMessage = null;
  _streamingThreadId = null;
}

function currentStreamingText() {
  return _streamParts.join('') + _streamBuffer;
}

function hasActiveStreamForThread(threadId) {
  return !!(
    threadId
    && _streamingThreadId === threadId
    && _streamingMessage?.isConnected
  );
}

function stashStreamingState() {
  if (_streamingThreadId) {
    let text = currentStreamingText();
    if (text.length > LIVE_WORK_MAX_CHARS) {
      text = '... earlier live work omitted ...\n' + text.slice(-LIVE_WORK_MAX_CHARS);
    }
    _streamSnapshots.set(_streamingThreadId, text);
  }
  resetStreamingState();
}

function clearStreamingSnapshot(threadId) {
  if (!threadId) return;
  _streamSnapshots.delete(threadId);
  if (_streamingThreadId === threadId) resetStreamingState();
}

function getOrCreateStreamingMessage(threadId) {
  if (_streamingMessage?.isConnected && _streamingThreadId === threadId) {
    return _streamingMessage;
  }

  if (_streamingThreadId) stashStreamingState();
  else resetStreamingState();

  const initialText = _streamSnapshots.get(threadId) || '';
  _streamSnapshots.delete(threadId);
  const group = getOrCreateActivityGroup();
  const message = document.createElement('div');
  message.className = 'activity-live-work';
  message.setAttribute('data-streaming', 'true');

  const header = document.createElement('button');
  header.type = 'button';
  header.className = 'activity-detail-header expanded';
  header.setAttribute('aria-expanded', 'true');
  header.innerHTML = '<span class="activity-detail-chevron">&#9656;</span>'
    + '<span class="activity-detail-label">Live work</span>';

  const body = document.createElement('div');
  body.className = 'activity-live-work-body expanded';
  const output = document.createElement('pre');
  output.className = 'activity-live-work-output';
  output.textContent = initialText;
  body.appendChild(output);
  header.addEventListener('click', () => {
    const expanded = body.classList.toggle('expanded');
    header.classList.toggle('expanded', expanded);
    header.setAttribute('aria-expanded', String(expanded));
  });
  message.appendChild(header);
  message.appendChild(body);
  group.appendChild(message);
  _streamParts = initialText ? [initialText] : [];
  _streamingMessage = message;
  _streamingThreadId = threadId;
  scheduleChatScrollToBottom();
  return message;
}

function flushStreamBuffer() {
  if (!_streamBuffer || !_streamingMessage?.isConnected) return;
  const chunk = _streamBuffer;
  _streamBuffer = '';
  _streamParts.push(chunk);
  let text = _streamParts.join('');
  if (text.length > LIVE_WORK_MAX_CHARS) {
    text = '... earlier live work omitted ...\n' + text.slice(-LIVE_WORK_MAX_CHARS);
    _streamParts = [text];
  }
  const content = _streamingMessage.querySelector('.activity-live-work-output');
  if (content) {
    content.textContent = text;
  }
  scheduleChatScrollToBottom();
}

function scheduleStreamRender() {
  if (_streamRenderFrame !== null) return;
  _streamRenderFrame = requestAnimationFrame(() => {
    _streamRenderFrame = null;
    flushStreamBuffer();
  });
}

// --- Response-delivery reconciliation --------------------------------------
// Done is broadcast before the final response. Track recent terminal responses
// so a missing response or an explicit stream gap can reconcile from history.
const _responseRenderedAt = new Map();

function markResponseRendered(threadId) {
  _responseRenderedAt.set(threadId, Date.now());
}

function didRenderResponse(threadId) {
  const at = _responseRenderedAt.get(threadId);
  if (!at) return false;
  // A render recorded within the last 3s counts as "this turn's response".
  return Date.now() - at < 3000;
}

function finishStreamingWork(threadId) {
  _streamSnapshots.delete(threadId);
  if (_streamingThreadId === threadId) {
    if (_streamRenderFrame !== null) {
      cancelAnimationFrame(_streamRenderFrame);
      _streamRenderFrame = null;
    }
    flushStreamBuffer();
    resetStreamingState();
  }
}

// --- Inline Tool Activity Cards ---

function getOrCreateActivityGroup() {
  if (_activeGroup?.isConnected) return _activeGroup;
  resetActivityState();
  const container = document.getElementById('chat-messages');
  const group = document.createElement('div');
  group.className = 'activity-group';
  container.appendChild(group);
  scheduleChatScrollToBottom();
  _activeGroup = group;
  _activeToolCards = {};
  _activityReasoning = null;
  _activityReasoningDecisions = new Map();
  return group;
}

function resetActivityState() {
  for (const name in _activeToolCards) {
    for (const entry of _activeToolCards[name]) clearInterval(entry.timer);
  }
  _activeGroup = null;
  _activeToolCards = {};
  _activityThinking = null;
  _activityReasoning = null;
  _activityReasoningDecisions = new Map();
}

function showActivityThinking(message) {
  const group = getOrCreateActivityGroup();
  if (_activityThinking) {
    // Already exists — just update text and un-hide
    _activityThinking.style.display = '';
    _activityThinking.querySelector('.activity-thinking-text').textContent = message;
  } else {
    _activityThinking = document.createElement('div');
    _activityThinking.className = 'activity-thinking';
    _activityThinking.innerHTML =
      '<span class="activity-thinking-dots">'
      + '<span class="activity-thinking-dot"></span>'
      + '<span class="activity-thinking-dot"></span>'
      + '<span class="activity-thinking-dot"></span>'
      + '</span>'
      + '<span class="activity-thinking-text"></span>';
    group.appendChild(_activityThinking);
    _activityThinking.querySelector('.activity-thinking-text').textContent = message;
  }
  scheduleChatScrollToBottom();
}

function removeActivityThinking() {
  if (_activityThinking) {
    _activityThinking.remove();
    _activityThinking = null;
  }
}

function showActivityReasoning(narrative, decisions) {
  const group = getOrCreateActivityGroup();
  for (const decision of decisions) {
    if (decision?.tool_name) {
      _activityReasoningDecisions.set(decision.tool_name, decision.rationale || '');
    }
  }
  const decisionCount = _activityReasoningDecisions.size;
  const generatedNarrative = /^Selected \d+ tools? based on task requirements and available context\.$/.test(narrative || '');
  const toolWord = decisionCount === 1 ? 'tool' : 'tools';
  const reasoning = {
    narrative: generatedNarrative
      ? 'Selected ' + decisionCount + ' ' + toolWord + ' based on task requirements and available context.'
      : (narrative || 'Selected tools based on task requirements and available context.'),
    decisions: Array.from(_activityReasoningDecisions, ([tool_name, rationale]) => ({
      tool_name,
      rationale,
    })),
  };
  if (!_activityReasoning) {
    _activityReasoning = createReasoningSummaryElement(reasoning, true);
    _activityReasoning.classList.add('activity-reasoning');
    group.appendChild(_activityReasoning);
  } else {
    renderReasoningSummary(_activityReasoning, reasoning);
  }
  scheduleChatScrollToBottom();
}

function addToolCard(name) {
  // Hide thinking instead of destroying — it may reappear between tool rounds
  if (_activityThinking) _activityThinking.style.display = 'none';
  const group = getOrCreateActivityGroup();

  const card = document.createElement('div');
  card.className = 'activity-tool-card';
  card.setAttribute('data-tool-name', name);
  card.setAttribute('data-status', 'running');

  const header = document.createElement('div');
  header.className = 'activity-tool-header';

  const icon = document.createElement('span');
  icon.className = 'activity-tool-icon';
  icon.innerHTML = '<div class="spinner"></div>';

  const toolName = document.createElement('span');
  toolName.className = 'activity-tool-name';
  toolName.textContent = name;

  const duration = document.createElement('span');
  duration.className = 'activity-tool-duration';
  duration.textContent = '';

  const chevron = document.createElement('span');
  chevron.className = 'activity-tool-chevron';
  chevron.innerHTML = '&#9656;';

  header.appendChild(icon);
  header.appendChild(toolName);
  header.appendChild(duration);
  header.appendChild(chevron);

  const body = document.createElement('div');
  body.className = 'activity-tool-body';

  const output = document.createElement('pre');
  output.className = 'activity-tool-output';
  body.appendChild(output);

  header.addEventListener('click', () => {
    body.classList.toggle('expanded');
    chevron.classList.toggle('expanded', body.classList.contains('expanded'));
  });

  card.appendChild(header);
  card.appendChild(body);
  group.appendChild(card);

  const startTime = Date.now();
  const timerInterval = setInterval(() => {
    const elapsed = (Date.now() - startTime) / 1000;
    if (elapsed > 300) { clearInterval(timerInterval); return; }
    duration.textContent = elapsed < 10 ? elapsed.toFixed(1) + 's' : Math.floor(elapsed) + 's';
  }, 100);

  if (!_activeToolCards[name]) _activeToolCards[name] = [];
  _activeToolCards[name].push({ card, startTime, timer: timerInterval, duration, icon, finalDuration: null });

  scheduleChatScrollToBottom();
}

function completeToolCard(name, success, error, parameters) {
  const entries = _activeToolCards[name];
  if (!entries || entries.length === 0) return;
  // Find first running card
  let entry = null;
  for (let i = 0; i < entries.length; i++) {
    if (entries[i].card.getAttribute('data-status') === 'running') {
      entry = entries[i];
      break;
    }
  }
  if (!entry) entry = entries[entries.length - 1];

  clearInterval(entry.timer);
  const elapsed = (Date.now() - entry.startTime) / 1000;
  entry.finalDuration = elapsed;
  entry.duration.textContent = elapsed < 10 ? elapsed.toFixed(1) + 's' : Math.floor(elapsed) + 's';
  entry.icon.innerHTML = success
    ? '<span class="activity-icon-success">&#10003;</span>'
    : '<span class="activity-icon-fail">&#10007;</span>';
  entry.card.setAttribute('data-status', success ? 'success' : 'fail');

  // For failed tools, populate the body with error details and auto-expand
  if (!success && (error || parameters)) {
    const output = entry.card.querySelector('.activity-tool-output');
    if (output) {
      let detail = '';
      if (parameters) {
        detail += 'Input:\n' + parameters + '\n\n';
      }
      if (error) {
        detail += 'Error:\n' + error;
      }
      output.textContent = detail;

      // Auto-expand so the error is immediately visible
      const body = entry.card.querySelector('.activity-tool-body');
      const chevron = entry.card.querySelector('.activity-tool-chevron');
      if (body) body.classList.add('expanded');
      if (chevron) chevron.classList.add('expanded');
    }
  }
}

function setToolCardOutput(name, preview) {
  const entries = _activeToolCards[name];
  if (!entries || entries.length === 0) return;
  // Find first card with empty output
  let entry = null;
  for (let i = 0; i < entries.length; i++) {
    const out = entries[i].card.querySelector('.activity-tool-output');
    if (out && !out.textContent) {
      entry = entries[i];
      break;
    }
  }
  if (!entry) entry = entries[entries.length - 1];

  const output = entry.card.querySelector('.activity-tool-output');
  if (output) {
    const truncated = preview.length > 2000 ? preview.substring(0, 2000) + '\n... (truncated)' : preview;
    output.textContent = truncated;
  }
}

function finalizeActivityGroup() {
  removeActivityThinking();
  if (!_activeGroup) return;

  // Stop all timers
  for (const name in _activeToolCards) {
    const entries = _activeToolCards[name];
    for (let i = 0; i < entries.length; i++) {
      clearInterval(entries[i].timer);
    }
  }

  // Count tools and total duration
  let toolCount = 0;
  let totalDuration = 0;
  for (const tname in _activeToolCards) {
    const tentries = _activeToolCards[tname];
    for (let j = 0; j < tentries.length; j++) {
      const entry = tentries[j];
      toolCount++;
      if (entry.finalDuration !== null) {
        totalDuration += entry.finalDuration;
      } else {
        // Tool was still running when finalized
        totalDuration += (Date.now() - entry.startTime) / 1000;
      }
    }
  }

  const detailNodes = Array.from(_activeGroup.children);
  if (detailNodes.length === 0) {
    _activeGroup.remove();
    _activeGroup = null;
    _activeToolCards = {};
    _activityReasoning = null;
    _activityReasoningDecisions = new Map();
    return;
  }

  // Keep live work, reasoning, and tools together under one durable work-log rail.
  const cardsContainer = document.createElement('div');
  cardsContainer.className = 'activity-cards-container';
  cardsContainer.style.display = 'none';

  for (const node of detailNodes) {
    cardsContainer.appendChild(node);
  }

  // Build summary line
  const durationStr = totalDuration < 10 ? totalDuration.toFixed(1) + 's' : Math.floor(totalDuration) + 's';
  const toolWord = toolCount === 1 ? 'tool' : 'tools';
  const summaryText = toolCount > 0 ? 'Work log - Used ' + toolCount + ' ' + toolWord : 'Work log';
  const summary = document.createElement('div');
  summary.className = 'activity-summary';
  summary.innerHTML = '<span class="activity-summary-chevron">&#9656;</span>'
    + '<span class="activity-summary-text"></span>'
    + (toolCount > 0 ? '<span class="activity-summary-duration">(' + durationStr + ')</span>' : '');
  summary.querySelector('.activity-summary-text').textContent = summaryText;

  summary.addEventListener('click', () => {
    const isOpen = cardsContainer.style.display !== 'none';
    cardsContainer.style.display = isOpen ? 'none' : 'block';
    summary.querySelector('.activity-summary-chevron').classList.toggle('expanded', !isOpen);
  });

  // Clear group and add summary + hidden cards
  _activeGroup.innerHTML = '';
  _activeGroup.classList.add('collapsed');
  _activeGroup.appendChild(summary);
  _activeGroup.appendChild(cardsContainer);

  _activeGroup = null;
  _activeToolCards = {};
  _activityReasoning = null;
  _activityReasoningDecisions = new Map();
}

function humanizeToolName(rawName) {
  if (!rawName) return '';
  return String(rawName)
    .replace(/[_-]+/g, ' ')
    .replace(/([a-z0-9])([A-Z])/g, '$1 $2')
    .replace(/^tool([a-zA-Z])/, 'tool $1')
    .replace(/\s+/g, ' ')
    .trim();
}

function showApproval(data) {
  if (_resolvedGateRequests.has(data.request_id)) return;
  // Avoid duplicate cards on reconnect/history refresh.
  const existing = document.querySelector('.approval-card[data-request-id="' + CSS.escape(data.request_id) + '"]');
  if (existing) return;

  const container = document.getElementById('chat-messages');
  const card = document.createElement('div');
  card.className = 'approval-card';
  card.setAttribute('data-request-id', data.request_id);

  const header = document.createElement('div');
  header.className = 'approval-header';
  header.textContent = I18n.t('approval.title');
  card.appendChild(header);

  const toolName = document.createElement('div');
  toolName.className = 'approval-tool-name';
  toolName.textContent = humanizeToolName(data.tool_name);
  card.appendChild(toolName);

  if (data.description) {
    const desc = document.createElement('div');
    desc.className = 'approval-description';
    desc.textContent = data.description;
    card.appendChild(desc);
  }

  if (data.parameters) {
    const paramsToggle = document.createElement('button');
    paramsToggle.className = 'approval-params-toggle';
    paramsToggle.textContent = I18n.t('approval.showParams');
    const paramsBlock = document.createElement('pre');
    paramsBlock.className = 'approval-params';
    paramsBlock.textContent = data.parameters;
    paramsBlock.style.display = 'none';
    paramsToggle.addEventListener('click', () => {
      const visible = paramsBlock.style.display !== 'none';
      paramsBlock.style.display = visible ? 'none' : 'block';
      paramsToggle.textContent = visible ? I18n.t('approval.showParams') : I18n.t('approval.hideParams');
    });
    card.appendChild(paramsToggle);
    card.appendChild(paramsBlock);
  }

  const actions = document.createElement('div');
  actions.className = 'approval-actions';

  const approveBtn = document.createElement('button');
  approveBtn.className = 'approve';
  approveBtn.textContent = I18n.t('approval.approve');
  approveBtn.addEventListener('click', () => sendApprovalAction(data.request_id, 'approve'));

  const denyBtn = document.createElement('button');
  denyBtn.className = 'deny';
  denyBtn.textContent = I18n.t('approval.deny');
  denyBtn.addEventListener('click', () => sendApprovalAction(data.request_id, 'deny'));

  actions.appendChild(approveBtn);
  if (data.allow_always !== false) {
    const alwaysBtn = document.createElement('button');
    alwaysBtn.className = 'always';
    alwaysBtn.textContent = I18n.t('approval.always');
    alwaysBtn.addEventListener('click', () => sendApprovalAction(data.request_id, 'always'));
    actions.appendChild(alwaysBtn);
  }
  actions.appendChild(denyBtn);
  card.appendChild(actions);

  container.appendChild(card);
  scheduleChatScrollToBottom();
}

function showJobCard(data) {
  const container = document.getElementById('chat-messages');
  const card = document.createElement('div');
  card.className = 'job-card';

  const icon = document.createElement('span');
  icon.className = 'job-card-icon';
  icon.textContent = '\u2692';
  card.appendChild(icon);

  const info = document.createElement('div');
  info.className = 'job-card-info';

  const title = document.createElement('div');
  title.className = 'job-card-title';
  title.textContent = data.title || I18n.t('sandbox.job');
  info.appendChild(title);

  const id = document.createElement('div');
  id.className = 'job-card-id';
  id.textContent = (data.job_id || '').substring(0, 8);
  info.appendChild(id);

  card.appendChild(info);

  const viewBtn = document.createElement('button');
  viewBtn.className = 'job-card-view';
  viewBtn.textContent = I18n.t('jobs.viewJob');
  viewBtn.addEventListener('click', () => {
    switchTab('jobs');
    openJobDetail(data.job_id);
  });
  card.appendChild(viewBtn);

  if (data.browse_url) {
    const browseBtn = document.createElement('a');
    browseBtn.className = 'job-card-browse';
    browseBtn.href = data.browse_url;
    browseBtn.target = '_blank';
    browseBtn.rel = 'noopener noreferrer';
    browseBtn.textContent = I18n.t('jobs.browse');
    card.appendChild(browseBtn);
  }

  container.appendChild(card);
  scheduleChatScrollToBottom();
}

// --- Auth card ---

function handleAuthRequired(data) {
  // Live legacy auth events may accompany an engine gate. Retain the exact
  // current-thread identity rather than resolving an extension-wide singleton.
  if (!data.request_id) {
    const gates = Array.from(_pendingGates.values()).filter((gate) =>
      isCurrentThread(gate.thread_id) &&
      gate.resume_kind?.Authentication?.credential_name === data.extension_name);
    if (gates.length === 1) data = { ...data, request_id: gates[0].request_id, thread_id: gates[0].thread_id };
  }
  if (data.auth_url || data.request_id) {
    setAuthFlowPending(true, data.instructions);
    // Engine gates request a credential directly, including non-OAuth gates.
    showAuthCard(data);
  } else {
    if (getConfigureOverlay(data.extension_name)) return;
    setAuthFlowPending(true, data.instructions);
    // Setup flow: fetch the extension's credential schema and show the multi-field
    // configure modal (the same UI used by the Extensions tab "Setup" button).
    showConfigureModal(data.extension_name);
  }
}

function handleAuthCompleted(data) {
  showToast(data.message, data.success ? 'success' : 'error');
  const card = getAuthCard(data.extension_name);
  if (card && card.getAttribute('data-request-id')) {
    // Extension-wide completion cannot resolve a particular engine request.
    if (!data.success) showAuthCardError(data.extension_name, data.message);
    loadPendingGates();
    return;
  }
  // Dismiss only the matching extension's UI so stale prompts are cleared.
  removeAuthCard(data.extension_name);
  closeConfigureModal(data.extension_name);
  if (!data.success) {
    setAuthFlowPending(!!getAuthCard() || !!getConfigureOverlay());
    if (currentTab === 'extensions') loadExtensions();
    enableChatInput();
    return;
  }
  setAuthFlowPending(!!getAuthCard() || !!getConfigureOverlay());
  if (currentTab === 'settings') refreshCurrentSettingsTab();
  enableChatInput();
}

function queryByDataAttribute(selector, attributeName, attributeValue) {
  if (typeof attributeValue !== 'string') return document.querySelector(selector);

  if (window.CSS && typeof window.CSS.escape === 'function') {
    return document.querySelector(
      selector + '[' + attributeName + '="' + window.CSS.escape(attributeValue) + '"]'
    );
  }

  const candidates = document.querySelectorAll(selector);
  for (const candidate of candidates) {
    if (candidate.getAttribute(attributeName) === attributeValue) return candidate;
  }
  return null;
}

function getAuthOverlay(extensionName) {
  return queryByDataAttribute('.auth-overlay', 'data-extension-name', extensionName);
}

function getAuthCard(extensionName) {
  return queryByDataAttribute('.auth-card', 'data-extension-name', extensionName);
}

function getConfigureOverlay(extensionName) {
  return queryByDataAttribute('.configure-overlay', 'data-extension-name', extensionName);
}

function showAuthCard(data) {
  // Keep a single global auth prompt so the experience is consistent across tabs.
  const existing = getAuthOverlay();
  if (existing) existing.remove();

  const overlay = document.createElement('div');
  overlay.className = 'auth-overlay';
  overlay.setAttribute('data-extension-name', data.extension_name);
  overlay.addEventListener('click', (e) => {
    if (e.target === overlay) cancelAuth(data.extension_name, data);
  });

  const card = document.createElement('div');
  card.className = 'auth-card auth-modal';
  card.setAttribute('data-extension-name', data.extension_name);
  if (data.request_id) card.setAttribute('data-request-id', data.request_id);
  if (data.thread_id) card.setAttribute('data-thread-id', data.thread_id);

  const header = document.createElement('div');
  header.className = 'auth-header';
  header.textContent = I18n.t('authRequired.title', {name: data.extension_name});
  card.appendChild(header);

  if (data.instructions) {
    const instr = document.createElement('div');
    instr.className = 'auth-instructions';
    instr.textContent = data.instructions;
    card.appendChild(instr);
  }

  const links = document.createElement('div');
  links.className = 'auth-links';

  if (data.auth_url) {
    const oauthBtn = document.createElement('button');
    oauthBtn.className = 'auth-oauth';
    oauthBtn.textContent = I18n.t('authRequired.authenticateWith', {name: data.extension_name});
    oauthBtn.addEventListener('click', () => {
      openOAuthUrl(data.auth_url);
    });
    links.appendChild(oauthBtn);
  }

  if (data.setup_url) {
    const setupLink = document.createElement('a');
    setupLink.href = data.setup_url;
    setupLink.target = '_blank';
    setupLink.rel = 'noopener noreferrer';
    setupLink.textContent = I18n.t('authRequired.getToken');
    links.appendChild(setupLink);
  }

  if (links.children.length > 0) {
    card.appendChild(links);
  }

  // Token input
  const tokenRow = document.createElement('div');
  tokenRow.className = 'auth-token-input';

  const tokenInput = document.createElement('input');
  tokenInput.type = 'password';
  tokenInput.placeholder = data.instructions
    || I18n.t('auth.extensionTokenPlaceholder')
    || I18n.t('auth.tokenPlaceholder');
  tokenInput.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') submitAuthToken(data.extension_name, tokenInput.value, data);
  });
  tokenRow.appendChild(tokenInput);
  card.appendChild(tokenRow);

  // Error display (hidden initially)
  const errorEl = document.createElement('div');
  errorEl.className = 'auth-error';
  errorEl.style.display = 'none';
  card.appendChild(errorEl);

  // Action buttons
  const actions = document.createElement('div');
  actions.className = 'auth-actions';

  const submitBtn = document.createElement('button');
  submitBtn.className = 'auth-submit';
  submitBtn.textContent = I18n.t('btn.submit');
  submitBtn.addEventListener('click', () => submitAuthToken(data.extension_name, tokenInput.value, data));

  const cancelBtn = document.createElement('button');
  cancelBtn.className = 'auth-cancel';
  cancelBtn.textContent = I18n.t('btn.cancel');
  cancelBtn.addEventListener('click', () => cancelAuth(data.extension_name, data));

  actions.appendChild(submitBtn);
  actions.appendChild(cancelBtn);
  card.appendChild(actions);

  overlay.appendChild(card);
  document.body.appendChild(overlay);
  tokenInput.focus();
}

function removeAuthCard(extensionName) {
  const overlay = getAuthOverlay(extensionName);
  if (overlay) {
    overlay.remove();
    return;
  }
  const card = getAuthCard(extensionName);
  if (card) {
    const parentOverlay = card.closest('.auth-overlay');
    if (parentOverlay) parentOverlay.remove();
    else card.remove();
  }
}

function submitAuthToken(extensionName, tokenValue, gate = {}) {
  if (!tokenValue || !tokenValue.trim()) return;

  // Disable submit button while in flight
  const card = getAuthCard(extensionName);
  if (card) {
    const btns = card.querySelectorAll('button');
    btns.forEach((b) => { b.disabled = true; });
  }

  apiFetch('/api/chat/auth-token', {
    method: 'POST',
    body: { extension_name: extensionName, token: tokenValue.trim(),
      request_id: gate.request_id, thread_id: gate.thread_id },
  }).then((result) => {
    if (result.success) {
      // A queued engine resume is not yet a resolution. Its SSE event or the
      // authoritative snapshot removes this exact gate, even after reconnect.
      if (gate.request_id) loadPendingGates();
      else {
        removeAuthCard(extensionName);
        enableChatInput();
      }
    } else {
      showAuthCardError(extensionName, result.message, gate.request_id);
    }
  }).catch((err) => {
    showAuthCardError(extensionName, 'Failed: ' + err.message, gate.request_id);
  });
}

function cancelAuth(extensionName, gate = {}) {
  const card = getAuthCard(extensionName);
  if (card) card.querySelectorAll('button').forEach((button) => { button.disabled = true; });
  return apiFetch('/api/chat/auth-cancel', {
    method: 'POST',
    body: { extension_name: extensionName, request_id: gate.request_id, thread_id: gate.thread_id },
  }).then((result) => {
    if (!result.success) {
      showAuthCardError(extensionName, result.message, gate.request_id);
      return;
    }
    if (gate.request_id) forgetPendingGate(gate.request_id);
    else {
      removeAuthCard(extensionName);
      setAuthFlowPending(false);
      enableChatInput();
    }
  }).catch((err) => {
    showAuthCardError(extensionName, 'Failed: ' + err.message, gate.request_id);
  });
}

function showAuthCardError(extensionName, message, requestId) {
  const card = getAuthCard(extensionName);
  if (!card || (requestId && card.getAttribute('data-request-id') !== requestId)) return;
  // Re-enable buttons
  const btns = card.querySelectorAll('button');
  btns.forEach((b) => { b.disabled = false; });
  // Show error
  const errorEl = card.querySelector('.auth-error');
  if (errorEl) {
    errorEl.textContent = message;
    errorEl.style.display = 'block';
  }
}

function setAuthFlowPending(pending, instructions) {
  authFlowPending = !!pending;
  const input = document.getElementById('chat-input');
  const btn = document.getElementById('send-btn');
  if (!input || !btn) return;
  if (authFlowPending) {
    input.disabled = true;
    btn.disabled = true;
    return;
  }
  if (!currentThreadIsReadOnly) {
    input.disabled = false;
    btn.disabled = false;
  }
}

function rememberPendingGate(gate) {
  if (!gate.request_id || _resolvedGateRequests.has(gate.request_id)) return;
  _pendingGateRevision++;
  _pendingGates.set(gate.request_id, { ..._pendingGates.get(gate.request_id), ...gate });
}

function forgetPendingGate(requestId) {
  const gate = _pendingGates.get(requestId);
  _pendingGateRevision++;
  _pendingGates.delete(requestId);
  _resolvedGateRequests.add(requestId);
  // Bound the stale-response tombstones for long-lived browser sessions.
  if (_resolvedGateRequests.size > 256) {
    _resolvedGateRequests.delete(_resolvedGateRequests.values().next().value);
  }
  const card = queryByDataAttribute('.approval-card', 'data-request-id', requestId);
  if (card) card.remove();
  const auth = gate && gate.resume_kind && gate.resume_kind.Authentication;
  const authCard = auth && getAuthCard(auth.credential_name);
  if (authCard && authCard.getAttribute('data-request-id') === requestId) {
    removeAuthCard(auth.credential_name);
  } else if (auth && !Array.from(_pendingGates.values()).some((pending) =>
    pending.resume_kind?.Authentication?.credential_name === auth.credential_name)) {
    removeAuthCard(auth.credential_name);
    closeConfigureModal(auth.credential_name);
  }
  if (auth && !getAuthCard() && !getConfigureOverlay()) {
    setAuthFlowPending(false);
    enableChatInput();
  }
}

function renderPendingGates() {
  for (const gate of _pendingGates.values()) {
    if (gate.thread_id && !isCurrentThread(gate.thread_id)) continue;
    const approval = gate.resume_kind && gate.resume_kind.Approval;
    if (approval) {
      showApproval({ ...gate, allow_always: approval.allow_always });
    }
    const auth = gate.resume_kind && gate.resume_kind.Authentication;
    const card = auth && getAuthCard(auth.credential_name);
    if (auth && (!card || card.getAttribute('data-request-id') !== gate.request_id)) {
      handleAuthRequired({
        extension_name: auth.credential_name,
        instructions: auth.instructions,
        auth_url: auth.auth_url || null,
        request_id: gate.request_id,
        thread_id: gate.thread_id,
      });
    }
  }
}

function loadPendingGates() {
  if (_pendingGateRetryTimer) { clearTimeout(_pendingGateRetryTimer); _pendingGateRetryTimer = null; }
  const sequence = ++_pendingGateRequestSequence;
  const revision = _pendingGateRevision;
  return apiFetch('/api/chat/pending-gates').then((data) => {
    if (sequence !== _pendingGateRequestSequence) return;
    // A live gate event supersedes an older snapshot, even if its HTTP reply
    // arrives later. Reconcile again rather than resurrect a resolved prompt.
    if (revision !== _pendingGateRevision) return loadPendingGates();
    const snapshot = new Map((data.gates || [])
      .filter((gate) => !_resolvedGateRequests.has(gate.request_id))
      .map((gate) => [gate.request_id, gate]));
    for (const gate of _pendingGates.values()) {
      // Only the engine snapshot is authoritative for engine gates. Legacy
      // approval cards still recover through history.pending_approval.
      if (gate.gate_name && !snapshot.has(gate.request_id)) forgetPendingGate(gate.request_id);
    }
    _pendingGates = snapshot;
    renderPendingGates();
  }).catch(() => {
    // Startup recovery or a transient HTTP failure must not require another
    // SSE disconnect before a still-pending approval becomes visible.
    if (sequence === _pendingGateRequestSequence && token && eventSource) {
      _pendingGateRetryTimer = setTimeout(loadPendingGates, 2000);
    }
  });
}

// --- Foreground-turn bookkeeping (WI#1216) ---------------------------------
// The live turn belongs to a user question, never to the tail of a history
// page: mission notices and orphan assistant rows are independent events
// (WI#1210) and can trail a question that is still running. The pending state
// is read from the newest question's own entry, so page order cannot decide it.
const _foregroundQuestionByThread = new Map();
// The displayed conversation has one history cursor. Keep the turn epoch of
// its first page even as scrolling moves the cursor through more notices.
let _historyCursorOrigin = null;
// The turn this client sent and whose reply has not rendered yet.
const _pendingClientTurnByThread = new Map();
// Notices are broadcast before persistence. Keep an overlay until a new
// standalone history row accounts for each occurrence, including equal texts.
const _liveNoticesByThread = new Map();
const _historyNoticeKeysByThread = new Map();
// A fresh page that already carried the answer of the turn this client was
// still watching, so the reply still in flight is not rendered a second time.
let _pageSettledReply = null;
const PAGE_SETTLED_REPLY_WINDOW_MS = 30000;
const HISTORY_STALE_RETRY_LIMIT = 2;

function isPendingTurn(turn) {
  return !!turn && !turn.response && (turn.state === 'Processing' || turn.state === 'Retrying');
}

// Whether a page entry owns a user question. Standalone entries (notices,
// orphan assistant rows) carry no user text and are always terminal.
function turnOwnsQuestion(turn) {
  return !!turn.user_input || turn.state !== 'Completed';
}

function newestQuestionTurn(turns) {
  for (let i = turns.length - 1; i >= 0; i--) {
    if (turnOwnsQuestion(turns[i])) return turns[i];
  }
  return null;
}

function questionKey(question) {
  return question ? JSON.stringify([question.started_at, question.user_input]) : null;
}

// History has no client_turn_id. An older question (even with the same answer)
// cannot stand in for a local send. Require its submitted text and a new
// question timestamp at/after the send for direct reply-deduplication evidence.
// Progress never depends on this browser/server text and clock comparison.
function isPendingClientQuestion(threadId, question) {
  const pending = _pendingClientTurnByThread.get(threadId);
  return !!pending && !!question
    && question.user_input === pending.content
    && Date.parse(question.started_at) >= pending.sentAt
    && questionKey(question) !== questionKey(pending.previousQuestion);
}

function isEarlierClientQuestion(threadId, question) {
  const pending = _pendingClientTurnByThread.get(threadId);
  return !!pending?.previousQuestion
    && questionKey(question) === questionKey(pending.previousQuestion);
}

// If the fresh page contains only notices, an older page can reveal the
// newest question while the same turn is still live.
function recordForegroundQuestion(threadId, question, hasMore) {
  _historyCursorOrigin = hasMore ? { threadId, epoch: liveEpoch(threadId) } : null;
  if (question) {
    _foregroundQuestionByThread.set(threadId, question);
    return;
  }
  _foregroundQuestionByThread.delete(threadId);
  // No question on this page. With no older rows the thread has no foreground
  // turn at all, so a stashed stream is stale. Otherwise the state is unknown
  // until we find the question: keep the snapshot for that page.
  if (!hasMore) _streamSnapshots.delete(threadId);
}

// Restore the stashed live work, or drop it once the newest question ended.
function reconcileForegroundTurn(threadId) {
  const question = _foregroundQuestionByThread.get(threadId);
  if (!question) return;
  // Only the known pre-send question is too old to settle a queued local send.
  // Progress follows the server question's state, independently of the stricter
  // reply-deduplication check (server clocks and attachment text can differ).
  if (isEarlierClientQuestion(threadId, question)) {
    if (_streamSnapshots.has(threadId)) getOrCreateStreamingMessage(threadId);
    return;
  }
  if (isPendingTurn(question)) {
    if (hasActiveStreamForThread(threadId)) return;
    if (_streamSnapshots.has(threadId)) {
      getOrCreateStreamingMessage(threadId);
    } else {
      showActivityThinking(question.error || 'Processing...');
    }
    return;
  }
  _streamSnapshots.delete(threadId);
  _pendingClientTurnByThread.delete(threadId);
}

// Arm the single-shot guard when a page already shows the answer of the turn
// this client was still watching.
function armPageSettledReply(threadId, question, previousQuestion) {
  // Reloading the same page must not disarm a reply still in transit.
  if (_pageSettledReply?.threadId === threadId
      && _pageSettledReply.questionKey === questionKey(question)
      && _pageSettledReply.content === question?.response) return;
  _pageSettledReply = null;
  if (!question || !question.response) return;
  const pending = _pendingClientTurnByThread.get(threadId);
  const observedTransition = isPendingTurn(previousQuestion)
    && questionKey(previousQuestion) === questionKey(question)
    && !isEarlierClientQuestion(threadId, question);
  if (pending) {
    if (!isPendingClientQuestion(threadId, question) && !observedTransition) return;
  } else if (!observedTransition) {
    return;
  }
  _pageSettledReply = {
    threadId,
    questionKey: questionKey(question),
    content: question.response,
    clientTurnId: pending?.clientTurnId || null,
    expiresAt: Date.now() + PAGE_SETTLED_REPLY_WINDOW_MS,
  };
  _pendingClientTurnByThread.delete(threadId);
}

// True when this reply is the one a fresh page already rendered. An event with
// no correlation to a user message never consumes the guard: notices and other
// broadcasts carry no `message_id` and always render.
function consumePageSettledReply(threadId, data) {
  const settled = _pageSettledReply;
  if (!settled || settled.threadId !== threadId) return false;
  if (Date.now() > settled.expiresAt) {
    _pageSettledReply = null;
    return false;
  }
  if (!data.message_id || settled.content !== data.content) return false;
  if (settled.clientTurnId && data.client_turn_id !== settled.clientTurnId) return false;
  _pageSettledReply = null;
  return true;
}

// A `response` event with no correlation to a user message is an independent
// event — a mission notice or another thread's broadcast — never the answer to
// the foreground question, including when only history knows it is pending.
function isIndependentReplyEvent(data) {
  return !data.message_id;
}

function noticeKey(turn) {
  if (turn.notice_id) return 'id:' + turn.notice_id;
  return JSON.stringify([turn.started_at, turn.response]);
}

function rememberLiveNotice(threadId, data) {
  const notices = _liveNoticesByThread.get(threadId) || [];
  const knownRows = _historyNoticeKeysByThread.get(threadId);
  const noticeId = data.notice_id || null;
  if (noticeId && (knownRows?.has(noticeKey(data))
      || notices.some((notice) => notice.noticeId === noticeId))) return null;
  const notice = {
    content: data.content,
    noticeId,
    // The live copy on screen, so a page that later carries its persisted row
    // can consume exactly that copy instead of showing the notice twice.
    element: null,
    // Unknown is different from an observed empty page. The first page may
    // contain older equal-text rows that were never on screen (BEF-2).
    knownRows: knownRows ? new Set(knownRows) : null,
  };
  notices.push(notice);
  _liveNoticesByThread.set(threadId, notices);
  return notice;
}

function noticeRows(turns) {
  const occurrences = new Map();
  return turns.filter((turn) => !turnOwnsQuestion(turn) && turn.response).map((turn) => {
    const key = noticeKey(turn);
    const occurrence = occurrences.get(key) || 0;
    occurrences.set(key, occurrence + 1);
    return {
      content: turn.response,
      noticeId: turn.notice_id || null,
      key: turn.notice_id ? key : JSON.stringify([key, occurrence]),
    };
  });
}

function reconcileLiveNotices(threadId, turns, fragment) {
  const rows = noticeRows(turns);
  const claimed = new Set();
  const remaining = (_liveNoticesByThread.get(threadId) || []).filter((notice) => {
    // Shared identity is authoritative even on the very first page and when
    // that page already contains a notice broadcast during the request.
    const row = notice.noticeId
      ? rows.find((row) => row.noticeId === notice.noticeId)
      : notice.knownRows && rows.find((row) => !row.noticeId && row.content === notice.content
        && !notice.knownRows.has(row.key) && !claimed.has(row.key));
    if (!row) return true;
    claimed.add(row.key);
    return false;
  });
  if (remaining.length) _liveNoticesByThread.set(threadId, remaining);
  else _liveNoticesByThread.delete(threadId);
  const knownRows = new Set(rows.map((row) => row.key));
  _historyNoticeKeysByThread.set(threadId, knownRows);
  remaining.forEach((notice) => {
    if (!notice.knownRows) notice.knownRows = new Set();
    knownRows.forEach((key) => notice.knownRows.add(key));
    notice.element = createMessageElement('assistant', notice.content);
    fragment.appendChild(notice.element);
  });
}

// An older page cannot re-render the whole conversation, so the notices it
// carries are reconciled against what is already on screen: its row consumes
// the matching live copy, and its ids join the known rows so a later delivery
// of the same id stays suppressed. Distinct equal-text rows stay in history
// order, because a page row is only ever matched to an overlay it accounts for.
function reconcileOlderPageNotices(threadId, turns) {
  const rows = noticeRows(turns);
  // Remember this page's ids first: a delivery of one of them that arrives
  // afterwards must stay suppressed even when no overlay is outstanding.
  const knownRows = new Set(_historyNoticeKeysByThread.get(threadId) || []);
  rows.forEach((row) => knownRows.add(row.key));
  _historyNoticeKeysByThread.set(threadId, knownRows);
  const notices = _liveNoticesByThread.get(threadId);
  if (!notices || !notices.length) return;
  const claimed = new Set();
  const remaining = notices.filter((notice) => {
    const row = notice.noticeId
      ? rows.find((row) => row.noticeId === notice.noticeId)
      : notice.knownRows && rows.find((row) => !row.noticeId && row.content === notice.content
        && !notice.knownRows.has(row.key) && !claimed.has(row.key));
    if (!row) return true;
    claimed.add(row.key);
    // The persisted row now sits at its place in history order.
    if (notice.element?.isConnected) notice.element.remove();
    return false;
  });
  if (remaining.length) _liveNoticesByThread.set(threadId, remaining);
  else _liveNoticesByThread.delete(threadId);
  remaining.forEach((notice) => {
    if (!notice.knownRows) notice.knownRows = new Set();
    knownRows.forEach((key) => notice.knownRows.add(key));
  });
}

function removeHistorySkeleton() {
  const container = document.getElementById('chat-messages');
  if (!container) return;
  container.querySelectorAll('.skeleton-container').forEach((el) => el.remove());
}

function loadHistory(before, beforeId, options) {
  clearSuggestionChips();
  const requestedThreadId = currentThreadId;
  const requestSequence = ++_historyRequestSequence;
  // A refresh of what is already on screen must not blank it: the replacement
  // page arrives in one mutation, and nothing is lost if it never does.
  const preserveDom = !!(options && options.preserveDom);
  // Depth of this request in the stale-page refresh chain, so a chain cannot
  // outlive its own limit however many times it is restarted.
  const staleDepth = (options && options.staleDepth) || 0;
  let historyUrl = '/api/chat/history?limit=50';
  if (currentThreadId) {
    historyUrl += '&thread_id=' + encodeURIComponent(currentThreadId);
  }
  if (before) {
    historyUrl += '&before=' + encodeURIComponent(before);
    // A page cursor is only exact when the id travels with the timestamp.
    if (beforeId) {
      historyUrl += '&before_id=' + encodeURIComponent(beforeId);
    }
  }

  const isPaginating = !!before;
  const preserveActiveStream = !isPaginating && hasActiveStreamForThread(requestedThreadId);
  if (isPaginating) loadingOlder = true;

  // Fresh loads replace the conversation. Older pages only prepend rows and
  // use the epoch of the original cursor to decide foreground progress.
  const requestEpoch = liveEpoch(requestedThreadId);

  // Show skeleton while loading (only for fresh loads)
  if (!isPaginating && !preserveDom) {
    _lastMessageDate = null;
    if (!preserveActiveStream) {
      _chatAutoScroll = true;
      if (_streamingThreadId) stashStreamingState();
      else resetStreamingState();
      const chatContainer = document.getElementById('chat-messages');
      chatContainer.innerHTML = '';
      chatContainer.appendChild(renderSkeleton('message', 3));
    }
  }

  apiFetch(historyUrl).then((data) => {
    if (requestSequence !== _historyRequestSequence || requestedThreadId !== currentThreadId) return;
    // The foreground turn ended or restarted while this page was in flight, so
    // the page describes a turn that no longer exists. Rendering it would
    // erase a reply that already arrived or revive progress that already ended.
    if (!isPaginating && requestEpoch !== liveEpoch(requestedThreadId)) {
      removeHistorySkeleton();
      // Ask again for a page that describes the turn as it is now, so a reply
      // rendered while this page was in flight is neither erased nor doubled.
      // Keep the DOM until that page lands.
      if (staleDepth >= HISTORY_STALE_RETRY_LIMIT) return;
      loadHistory(undefined, undefined, { preserveDom: true, staleDepth: staleDepth + 1 });
      return;
    }
    const container = document.getElementById('chat-messages');

    if (!isPaginating) {
      const preservedScrollTop = preserveActiveStream ? container.scrollTop : null;
      // Chunks may have arrived while history was loading. Keep latest text
      // before replacing current DOM in one mutation.
      if (_streamingThreadId) stashStreamingState();

      // Fresh load: build off-DOM, then replace the skeleton in one mutation.
      const fragment = document.createDocumentFragment();
      for (const turn of data.turns) {
        if (turn.user_input) {
          maybeInsertTimeSeparator(fragment, turn.started_at);
          fragment.appendChild(createMessageElement('user', turn.user_input, { timestamp: turn.started_at }));
        }
        appendTurnTools(fragment, turn);
        if (turn.failure_kind && turn.error) {
          fragment.appendChild(createMessageElement('system', turn.failure_kind + ': ' + turn.error));
        }
        if (turn.response) {
          const responseTs = turn.completed_at || turn.started_at;
          maybeInsertTimeSeparator(fragment, responseTs);
          fragment.appendChild(createMessageElement('assistant', turn.response, { timestamp: responseTs }));
        }
      }
      reconcileLiveNotices(requestedThreadId, data.turns, fragment);
      resetActivityState();
      container.replaceChildren(fragment);
      // Show welcome card when history is empty
      if (data.turns.length === 0) {
        showWelcomeCard();
      }
      // Decide the foreground turn from the newest question on this page, not
      // from its tail: a trailing notice must not discard the live work of a
      // question that is still running (WI#1216).
      const question = newestQuestionTurn(data.turns);
      const previousQuestion = _foregroundQuestionByThread.get(requestedThreadId);
      armPageSettledReply(requestedThreadId, question, previousQuestion);
      recordForegroundQuestion(requestedThreadId, question, data.has_more);
      reconcileForegroundTurn(requestedThreadId);
      // Re-render pending approval card if the thread is awaiting approval
      if (data.pending_approval) {
        showApproval(data.pending_approval);
      }
      // Cached/live gates survive the DOM replacement regardless of which
      // recovery request returned first. Refresh on thread switches as well.
      renderPendingGates();
      loadPendingGates();
      if (preservedScrollTop !== null && !_chatAutoScroll) {
        container.scrollTop = preservedScrollTop;
      }
      scheduleChatScrollToBottom(!preserveActiveStream);
    } else {
      // Pagination: prepend older messages
      const savedHeight = container.scrollHeight;
      const fragment = document.createDocumentFragment();
      for (const turn of data.turns) {
        if (turn.user_input) {
          const userDiv = createMessageElement('user', turn.user_input, { timestamp: turn.started_at });
          fragment.appendChild(userDiv);
        }
        appendTurnTools(fragment, turn);
        if (turn.failure_kind && turn.error) {
          fragment.appendChild(createMessageElement('system', turn.failure_kind + ': ' + turn.error));
        }
        if (turn.response) {
          const assistantDiv = createMessageElement('assistant', turn.response, { timestamp: turn.completed_at || turn.started_at });
          fragment.appendChild(assistantDiv);
        }
      }
      container.insertBefore(fragment, container.firstChild);
      // Restore scroll position so the user doesn't jump
      container.scrollTop = container.scrollHeight - savedHeight;
      reconcileOlderPageNotices(requestedThreadId, data.turns);
      // The exclusive cursor omits any answer written since the first page.
      // A reply or new send before or during this scroll supersedes an older
      // pending marker, but the history and notice IDs above still belong here.
      if (!_foregroundQuestionByThread.has(requestedThreadId)
          && _historyCursorOrigin?.threadId === requestedThreadId
          && _historyCursorOrigin.epoch === liveEpoch(requestedThreadId)) {
        const olderQuestion = newestQuestionTurn(data.turns);
        if (olderQuestion) {
          _foregroundQuestionByThread.set(requestedThreadId, olderQuestion);
          reconcileForegroundTurn(requestedThreadId);
        }
      }
    }

    hasMore = data.has_more || false;
    oldestTimestamp = data.oldest_timestamp || null;
    oldestMessageId = data.oldest_message_id || null;
  }).catch(() => {
    // No history or no active thread
  }).finally(() => {
    if (requestSequence === _historyRequestSequence) {
      loadingOlder = false;
      removeScrollSpinner();
    }
  });
}

// Create a message DOM element without appending it (for prepend operations)
function createMessageElement(role, content, options) {
  const div = document.createElement('div');
  div.className = 'message ' + role;

  const ts = document.createElement('span');
  ts.className = 'message-timestamp';
  // M6: history loads pass the server timestamp via options.timestamp so
  // reloaded threads show real send times instead of the page-load time.
  let tsDate = options && options.timestamp ? new Date(options.timestamp) : new Date();
  if (isNaN(tsDate.getTime())) tsDate = new Date();
  ts.textContent = tsDate.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  div.appendChild(ts);

  // Message content
  const contentEl = document.createElement('div');
  contentEl.className = 'message-content';
  if (role === 'user' || role === 'system') {
    contentEl.textContent = content;
  } else {
    if (!options?.streaming) div.setAttribute('data-raw', content);
    if (options?.plainText) {
      contentEl.textContent = content;
    } else {
      contentEl.innerHTML = renderMarkdown(content);
    }
  }
  div.appendChild(contentEl);

  if (role === 'assistant' || role === 'user') {
    div.classList.add('has-copy');
    if (role === 'user') div.setAttribute('data-copy-text', content);
    const copyBtn = document.createElement('button');
    copyBtn.className = 'message-copy-btn';
    copyBtn.type = 'button';
    copyBtn.setAttribute('aria-label', 'Copy message');
    copyBtn.textContent = 'Copy';
    copyBtn.addEventListener('click', (e) => {
      e.stopPropagation();
      copyMessage(copyBtn);
    });
    div.appendChild(copyBtn);
  }

  return div;
}

function addToolCallsSummary(toolCalls) {
  const container = document.getElementById('chat-messages');
  container.appendChild(createToolCallsSummaryElement(toolCalls));
  scheduleChatScrollToBottom();
}

function createReasoningSummaryElement(reasoning, expanded) {
  const div = document.createElement('div');
  div.className = 'reasoning-summary';

  const header = document.createElement('button');
  header.type = 'button';
  header.className = 'reasoning-summary-header';
  header.setAttribute('aria-expanded', String(!!expanded));
  header.innerHTML = '<span class="reasoning-summary-chevron">&#9656;</span>'
    + '<span>Reasoning summary</span>';

  const body = document.createElement('div');
  body.className = 'reasoning-summary-body';
  if (expanded) {
    header.classList.add('expanded');
    body.classList.add('expanded');
  }
  header.addEventListener('click', () => {
    const isExpanded = body.classList.toggle('expanded');
    header.classList.toggle('expanded', isExpanded);
    header.setAttribute('aria-expanded', String(isExpanded));
  });

  const narrative = document.createElement('div');
  narrative.className = 'reasoning-summary-narrative';
  const decisions = document.createElement('div');
  decisions.className = 'reasoning-summary-decisions';
  body.appendChild(narrative);
  body.appendChild(decisions);
  div.appendChild(header);
  div.appendChild(body);
  renderReasoningSummary(div, reasoning);
  return div;
}

function renderReasoningSummary(element, reasoning) {
  const narrative = element.querySelector('.reasoning-summary-narrative');
  const decisions = element.querySelector('.reasoning-summary-decisions');
  if (narrative) narrative.textContent = reasoning?.narrative || '';
  if (!decisions) return;
  decisions.replaceChildren();
  for (const decision of reasoning?.decisions || []) {
    const row = document.createElement('div');
    row.className = 'reasoning-decision';
    const tool = document.createElement('span');
    tool.className = 'reasoning-decision-tool';
    tool.textContent = decision.tool_name;
    const rationale = document.createElement('span');
    rationale.className = 'reasoning-decision-rationale';
    rationale.textContent = decision.rationale;
    row.appendChild(tool);
    row.appendChild(rationale);
    decisions.appendChild(row);
  }
}

// Keep each imported preamble immediately before the calls it introduced.
function appendTurnTools(fragment, turn) {
  const appendPreamble = (text) => {
    fragment.appendChild(createMessageElement('assistant', text, { timestamp: turn.started_at }));
  };
  if (turn.preamble) appendPreamble(turn.preamble);
  if (turn.reasoning) {
    fragment.appendChild(createReasoningSummaryElement(turn.reasoning, false));
  }
  let batch = [];
  for (const call of turn.tool_calls || []) {
    if (call.preamble) {
      if (batch.length) fragment.appendChild(createToolCallsSummaryElement(batch));
      batch = [];
      appendPreamble(call.preamble);
    }
    batch.push(call);
  }
  if (batch.length) fragment.appendChild(createToolCallsSummaryElement(batch));
  if (turn.after_tools) appendPreamble(turn.after_tools);
}

function createToolCallsSummaryElement(toolCalls) {
  const div = document.createElement('div');
  div.className = 'tool-calls-summary';

  const header = document.createElement('div');
  header.className = 'tool-calls-header';
  header.textContent = toolCalls.length + ' tool' + (toolCalls.length !== 1 ? 's' : '') + ' used';
  const missing = toolCalls.filter((tc) => tc.result_missing).length;
  if (missing) {
    header.textContent += ` · ${missing} result${missing === 1 ? '' : 's'} unavailable`;
  }
  div.appendChild(header);

  const list = document.createElement('div');
  list.className = 'tool-calls-list';

  for (const tc of toolCalls) {
    const item = document.createElement('div');
    item.className = 'tool-call-item' + (tc.has_error ? ' tool-error' : '');

    const icon = tc.result_missing ? '?' : tc.has_error ? '\u2717' : '\u2713';
    const nameSpan = document.createElement('span');
    nameSpan.className = 'tool-call-name';
    nameSpan.textContent = icon + ' ' + tc.name + (tc.result_missing ? ' (result unavailable)' : '');
    item.appendChild(nameSpan);

    if (tc.result_preview) {
      const preview = document.createElement('div');
      preview.className = 'tool-call-preview';
      preview.textContent = tc.result_preview;
      item.appendChild(preview);
    }
    if (tc.error) {
      const errDiv = document.createElement('div');
      errDiv.className = 'tool-call-error-text';
      errDiv.textContent = tc.error;
      item.appendChild(errDiv);
    }

    list.appendChild(item);
  }

  div.appendChild(list);

  header.style.cursor = 'pointer';
  header.addEventListener('click', () => {
    list.classList.toggle('expanded');
    header.classList.toggle('expanded');
  });

  return div;
}

function removeScrollSpinner() {
  const spinner = document.getElementById('scroll-load-spinner');
  if (spinner) spinner.remove();
}

// --- Threads ---

function threadTitle(thread) {
  if (thread.title) return thread.title;
  const ch = thread.channel || 'gateway';
  if (thread.thread_type === 'heartbeat') return 'Heartbeat Alerts';
  if (thread.thread_type === 'routine') return 'Routine';
  if (ch !== 'gateway') return ch.charAt(0).toUpperCase() + ch.slice(1);
  if (thread.turn_count === 0) return 'New chat';
  return thread.id.substring(0, 8);
}

function relativeTime(isoStr) {
  if (!isoStr) return '';
  const diff = Date.now() - new Date(isoStr).getTime();
  const mins = Math.floor(diff / 60000);
  if (mins < 1) return 'now';
  if (mins < 60) return mins + 'm ago';
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) return hrs + 'h ago';
  const days = Math.floor(hrs / 24);
  return days + 'd ago';
}

function isReadOnlyChannel(channel) {
  return channel && channel !== 'gateway' && channel !== 'routine' && channel !== 'heartbeat';
}

function debouncedLoadThreads() {
  if (_loadThreadsTimer) clearTimeout(_loadThreadsTimer);
  _loadThreadsTimer = setTimeout(() => { _loadThreadsTimer = null; loadThreads(); }, 500);
}

function createThreadRow(thread) {
  const item = document.createElement('div');
  item.className = 'thread-item';
  item.dataset.threadId = thread.id;

  const label = document.createElement('span');
  label.className = 'thread-label';
  item.appendChild(label);

  const meta = document.createElement('span');
  meta.className = 'thread-meta';
  item.appendChild(meta);

  item.addEventListener('click', () => switchThread(item.dataset.threadId));
  return item;
}

function updateThreadRow(item, thread) {
  const isActive = thread.id === currentThreadId;
  const className = 'thread-item' + (isActive ? ' active' : '');
  if (item.className !== className) item.className = className;
  item.dataset.threadId = thread.id;

  const label = item.querySelector('.thread-label');
  const title = threadTitle(thread);
  const labelTitle = (thread.title || '') + ' (' + thread.id + ')';
  if (label.textContent !== title) label.textContent = title;
  if (label.title !== labelTitle) label.title = labelTitle;

  const channel = thread.channel || 'gateway';
  let badge = item.querySelector('.thread-badge');
  if (channel === 'gateway') {
    if (badge) badge.remove();
  } else {
    if (!badge) {
      badge = document.createElement('span');
      item.insertBefore(badge, label);
    }
    const badgeClass = 'thread-badge thread-badge-' + channel;
    if (badge.className !== badgeClass) badge.className = badgeClass;
    if (badge.textContent !== channel) badge.textContent = channel;
  }

  const meta = item.querySelector('.thread-meta');
  const updatedAt = relativeTime(thread.updated_at);
  if (meta.textContent !== updatedAt) meta.textContent = updatedAt;

  const unread = unreadThreads.get(thread.id) || 0;
  const unreadText = unread > 9 ? '9+' : String(unread);
  let unreadElement = item.querySelector('.thread-unread');
  if (unread > 0 && !isActive) {
    if (!unreadElement) {
      unreadElement = document.createElement('span');
      unreadElement.className = 'thread-unread';
      item.appendChild(unreadElement);
    }
    if (unreadElement.textContent !== unreadText) unreadElement.textContent = unreadText;
  } else if (unreadElement) {
    unreadElement.remove();
  }
}

function reconcileThreadRows(list, threads) {
  const existingRows = new Map();
  for (const child of Array.from(list.children)) {
    if (child.dataset.threadId) {
      existingRows.set(child.dataset.threadId, child);
    } else {
      child.remove();
    }
  }

  let cursor = list.firstElementChild;
  for (const thread of threads) {
    const item = existingRows.get(thread.id) || createThreadRow(thread);
    updateThreadRow(item, thread);
    if (item !== cursor) list.insertBefore(item, cursor);
    cursor = item.nextElementSibling;
    existingRows.delete(thread.id);
  }

  for (const staleRow of existingRows.values()) staleRow.remove();
}

function loadThreads() {
  // Show skeleton while loading
  const threadListEl = document.getElementById('thread-list');
  if (threadListEl && threadListEl.children.length === 0) {
    threadListEl.innerHTML = '';
    threadListEl.appendChild(renderSkeleton('row', 4));
  }

  apiFetch('/api/chat/threads').then((data) => {
    // Pinned assistant thread
    if (data.assistant_thread) {
      assistantThreadId = data.assistant_thread.id;
      const el = document.getElementById('assistant-thread');
      const isActive = currentThreadId === assistantThreadId;
      el.classList.toggle('active', isActive);
      const labelEl = document.getElementById('assistant-label');
      if (labelEl && labelEl.textContent !== 'Assistant') labelEl.textContent = 'Assistant';
      const meta = document.getElementById('assistant-meta');
      const updatedAt = relativeTime(data.assistant_thread.updated_at);
      if (meta.textContent !== updatedAt) meta.textContent = updatedAt;
    }

    // Regular threads
    const list = document.getElementById('thread-list');
    const threads = data.threads || [];
    reconcileThreadRows(list, threads);

    // Default to assistant thread on first load if no thread selected
    if (!currentThreadId && assistantThreadId) {
      switchToAssistant();
    }

    // Enable/disable chat input based on channel type
    if (currentThreadId) {
      const currentThread = threads.find(t => t.id === currentThreadId);
      const ch = currentThread ? currentThread.channel : 'gateway';
      currentThreadIsReadOnly = isReadOnlyChannel(ch);
      if (currentThreadIsReadOnly) {
        disableChatInputReadOnly();
      } else {
        enableChatInput();
      }
    }
  }).catch(() => {});
}

function disableChatInputReadOnly() {
  const input = document.getElementById('chat-input');
  const btn = document.getElementById('send-btn');
  if (input) {
    input.disabled = true;
    input.placeholder = 'Read-only thread (external channel)';
  }
  if (btn) btn.disabled = true;
}

function switchToAssistant() {
  if (!assistantThreadId) return;
  finalizeActivityGroup();
  currentThreadId = assistantThreadId;
  currentThreadIsReadOnly = false;
  unreadThreads.delete(assistantThreadId);
  hasMore = false;
  oldestTimestamp = null;
  oldestMessageId = null;
  loadHistory();
  loadThreads();
  if (window.innerWidth <= 768) {
    const sidebar = document.getElementById('thread-sidebar');
    sidebar.classList.remove('expanded-mobile');
    document.getElementById('thread-toggle-btn').innerHTML = '&raquo;';
  }
}

function switchThread(threadId) {
  clearSuggestionChips();
  finalizeActivityGroup();
  currentThreadId = threadId;
  unreadThreads.delete(threadId);
  hasMore = false;
  oldestTimestamp = null;
  oldestMessageId = null;
  loadHistory();
  loadThreads();
  if (window.innerWidth <= 768) {
    const sidebar = document.getElementById('thread-sidebar');
    sidebar.classList.remove('expanded-mobile');
    document.getElementById('thread-toggle-btn').innerHTML = '&raquo;';
  }
}

function createNewThread() {
  apiFetch('/api/chat/thread/new', { method: 'POST' }).then((data) => {
    if (_streamingThreadId) stashStreamingState();
    currentThreadId = data.id || null;
    document.getElementById('chat-messages').innerHTML = '';
    showWelcomeCard();
    loadThreads();
  }).catch((err) => {
    showToast('Failed to create thread: ' + err.message, 'error');
  });
}

function toggleThreadSidebar() {
  const sidebar = document.getElementById('thread-sidebar');
  const isMobile = window.innerWidth <= 768;
  if (isMobile) {
    sidebar.classList.toggle('expanded-mobile');
  } else {
    sidebar.classList.toggle('collapsed');
  }
  const btn = document.getElementById('thread-toggle-btn');
  const isOpen = isMobile
    ? sidebar.classList.contains('expanded-mobile')
    : !sidebar.classList.contains('collapsed');
  btn.innerHTML = isOpen ? '&laquo;' : '&raquo;';
}

// Chat input auto-resize and keyboard handling
const chatInput = document.getElementById('chat-input');
chatInput.addEventListener('keydown', (e) => {
  const acEl = document.getElementById('slash-autocomplete');
  const acVisible = acEl && acEl.style.display !== 'none';

  // Accept first suggestion with Tab (plain Tab only, not Shift+Tab)
  if (e.key === 'Tab' && !e.shiftKey && !acVisible && _ghostSuggestion && chatInput.value === '') {
    e.preventDefault();
    chatInput.value = _ghostSuggestion;
    clearSuggestionChips();
    autoResizeTextarea(chatInput);
    return;
  }

  if (acVisible) {
    const items = acEl.querySelectorAll('.slash-ac-item');
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      _slashSelected = Math.min(_slashSelected + 1, items.length - 1);
      updateSlashHighlight();
      return;
    }
    if (e.key === 'ArrowUp') {
      e.preventDefault();
      _slashSelected = Math.max(_slashSelected - 1, -1);
      updateSlashHighlight();
      return;
    }
    if (e.key === 'Tab' || e.key === 'Enter') {
      e.preventDefault();
      const pick = _slashSelected >= 0 ? _slashMatches[_slashSelected] : _slashMatches[0];
      if (pick) selectSlashItem(pick.cmd);
      return;
    }
    if (e.key === 'Escape') {
      e.preventDefault();
      hideSlashAutocomplete();
      return;
    }
  }

  // Safari fires compositionend before keydown, so e.isComposing is already false
  // when Enter confirms IME input. keyCode 229 (VK_PROCESS) catches this case.
  // See https://bugs.webkit.org/show_bug.cgi?id=165004
  if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && e.keyCode !== 229) {
    e.preventDefault();
    hideSlashAutocomplete();
    sendMessage();
  }
});
chatInput.addEventListener('input', () => {
  autoResizeTextarea(chatInput);
  filterSlashCommands(chatInput.value);
  const ghost = document.getElementById('ghost-text');
  const wrapper = chatInput.closest('.chat-input-wrapper');
  if (chatInput.value !== '') {
    ghost.style.display = 'none';
    wrapper.classList.remove('has-ghost');
  } else if (_ghostSuggestion) {
    ghost.textContent = _ghostSuggestion;
    ghost.style.display = 'block';
    wrapper.classList.add('has-ghost');
  }
  const sendBtn = document.getElementById('send-btn');
  if (sendBtn) {
    sendBtn.classList.toggle('active', chatInput.value.trim().length > 0);
  }
});
chatInput.addEventListener('blur', () => {
  // Small delay so mousedown on autocomplete item fires first
  setTimeout(hideSlashAutocomplete, 150);
});

// Infinite scroll: load older messages when scrolled near the top
document.getElementById('chat-messages').addEventListener('scroll', function () {
  _chatAutoScroll = isChatNearBottom(this);
  if (this.scrollTop < 100 && hasMore && !loadingOlder) {
    loadingOlder = true;
    // Show spinner at top
    const spinner = document.createElement('div');
    spinner.id = 'scroll-load-spinner';
    spinner.className = 'scroll-load-spinner';
    spinner.innerHTML = '<div class="spinner"></div> ' + escapeHtml(I18n.t('chat.loadingOlder'));
    this.insertBefore(spinner, this.firstChild);
    loadHistory(oldestTimestamp, oldestMessageId);
  }
});

const _textareaResizeFrames = new WeakMap();

function autoResizeTextarea(el) {
  if (_textareaResizeFrames.has(el)) return;
  const frame = requestAnimationFrame(() => {
    _textareaResizeFrames.delete(el);
    if (!el.isConnected) return;
    el.style.height = 'auto';
    el.style.height = Math.min(el.scrollHeight, 120) + 'px';
  });
  _textareaResizeFrames.set(el, frame);
}

// --- Tabs ---

let _tabIndicatorFrame = null;

document.querySelectorAll('.tab-bar button[data-tab]').forEach((btn) => {
  btn.addEventListener('click', () => {
    const tab = btn.getAttribute('data-tab');
    switchTab(tab);
  });
});

function switchTab(tab) {
  currentTab = tab;
  document.querySelectorAll('.tab-bar button[data-tab]').forEach((b) => {
    b.classList.toggle('active', b.getAttribute('data-tab') === tab);
  });
  document.querySelectorAll('.tab-panel').forEach((p) => {
    p.classList.toggle('active', p.id === 'tab-' + tab);
  });
  applyAriaAttributes();

  if (tab === 'memory') loadMemoryTree();
  if (tab === 'jobs') loadJobs();
  if (tab === 'routines') loadRoutines();
  if (tab === 'missions') loadMissions();
  if (tab === 'logs') {
    flushDeferredLogEntries();
    scheduleLogFilters();
  }
  if (tab === 'settings') {
    loadSettingsSubtab(currentSettingsSubtab);
  } else {
    stopPairingPoll();
  }
  scheduleTabIndicatorUpdate();
}

function scheduleTabIndicatorUpdate() {
  if (_tabIndicatorFrame !== null) return;
  _tabIndicatorFrame = requestAnimationFrame(() => {
    _tabIndicatorFrame = null;
    updateTabIndicator();
  });
}

function updateTabIndicator() {
  const indicator = document.getElementById('tab-indicator');
  if (!indicator) return;
  const activeBtn = document.querySelector('.tab-bar button[data-tab].active');
  if (!activeBtn) {
    indicator.style.opacity = '0';
    return;
  }
  const bar = activeBtn.closest('.tab-bar');
  const barRect = bar.getBoundingClientRect();
  const btnRect = activeBtn.getBoundingClientRect();
  const offset = btnRect.left - barRect.left;
  indicator.style.transform = 'translate3d(' + offset + 'px, 0, 0) scaleX(' + btnRect.width + ')';
  indicator.style.opacity = '1';
}

window.addEventListener('resize', scheduleTabIndicatorUpdate);

// --- Memory (filesystem tree) ---

let memorySearchTimeout = null;
let currentMemoryPath = null;
let currentMemoryContent = null;
// Monotonic guard against out-of-order memory reads (H3)
let _memoryReadRequestId = 0;
// Path captured when the editor was opened; save refuses mismatches (H3)
let memoryEditorPath = null;
// Baseline for dirty-state tracking of the memory editor (M12)
let _memoryEditBaseline = null;
// Tree state: nested nodes persisted across renders
// { name, path, is_dir, children: [] | null, expanded: bool, loaded: bool }
let memoryTreeState = null;

document.getElementById('memory-search').addEventListener('input', (e) => {
  clearTimeout(memorySearchTimeout);
  const query = e.target.value.trim();
  if (!query) {
    loadMemoryTree();
    return;
  }
  memorySearchTimeout = setTimeout(() => searchMemory(query), 300);
});

function loadMemoryTree() {
  // Only load top-level on first load (or refresh)
  apiFetch('/api/memory/list?path=').then((data) => {
    memoryTreeState = data.entries.map((e) => ({
      name: e.name,
      path: e.path,
      is_dir: e.is_dir,
      children: e.is_dir ? null : undefined,
      expanded: false,
      loaded: false,
    }));
    renderTree();
  }).catch((err) => {
    // L1: a failed load must not look like an empty workspace
    memoryTreeState = null;
    const container = document.getElementById('memory-tree');
    container.innerHTML = '';
    const row = document.createElement('div');
    row.className = 'tree-item';
    row.style.color = 'var(--text-secondary)';
    row.textContent = I18n.t('memory.loadFailed') + ': ' + err.message + ' ';
    const retryBtn = document.createElement('button');
    retryBtn.className = 'btn-secondary';
    retryBtn.textContent = I18n.t('chat.retry');
    retryBtn.addEventListener('click', () => loadMemoryTree());
    row.appendChild(retryBtn);
    container.appendChild(row);
  });
}

function renderTree() {
  const container = document.getElementById('memory-tree');
  container.innerHTML = '';
  if (!memoryTreeState || memoryTreeState.length === 0) {
    container.innerHTML = '<div class="tree-item" style="color:var(--text-secondary)">' + escapeHtml(I18n.t('memory.empty')) + '</div>';
    return;
  }
  renderNodes(memoryTreeState, container, 0);
}

function renderNodes(nodes, container, depth) {
  for (const node of nodes) {
    const row = document.createElement('div');
    row.className = 'tree-row';
    row.style.paddingLeft = (depth * 16 + 8) + 'px';
    row.tabIndex = 0;
    row.setAttribute('role', 'treeitem');

    if (node.is_dir) {
      row.setAttribute('aria-expanded', node.expanded ? 'true' : 'false');
      const arrow = document.createElement('span');
      arrow.className = 'expand-arrow' + (node.expanded ? ' expanded' : '');
      arrow.textContent = '\u25B6';
      row.appendChild(arrow);

      const label = document.createElement('span');
      label.className = 'tree-label dir';
      label.textContent = node.name;
      row.appendChild(label);

      row.addEventListener('click', () => toggleExpand(node));
      row.addEventListener('keydown', (e) => {
        if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); toggleExpand(node); }
      });
    } else {
      const spacer = document.createElement('span');
      spacer.className = 'expand-arrow-spacer';
      row.appendChild(spacer);

      const label = document.createElement('span');
      label.className = 'tree-label file';
      label.textContent = node.name;
      row.appendChild(label);

      row.addEventListener('click', () => readMemoryFile(node.path));
      row.addEventListener('keydown', (e) => {
        if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); readMemoryFile(node.path); }
      });
    }

    container.appendChild(row);

    if (node.is_dir && node.expanded && node.children) {
      const childContainer = document.createElement('div');
      childContainer.className = 'tree-children';
      renderNodes(node.children, childContainer, depth + 1);
      container.appendChild(childContainer);
    }
  }
}

function toggleExpand(node) {
  if (node.expanded) {
    node.expanded = false;
    renderTree();
    return;
  }

  if (node.loaded) {
    node.expanded = true;
    renderTree();
    return;
  }

  // Lazy-load children
  apiFetch('/api/memory/list?path=' + encodeURIComponent(node.path)).then((data) => {
    node.children = data.entries.map((e) => ({
      name: e.name,
      path: e.path,
      is_dir: e.is_dir,
      children: e.is_dir ? null : undefined,
      expanded: false,
      loaded: false,
    }));
    node.loaded = true;
    node.expanded = true;
    renderTree();
  }).catch(() => {});
}

function isMemoryEditDirty() {
  const editor = document.getElementById('memory-editor');
  if (!editor || editor.style.display === 'none') return false;
  if (_memoryEditBaseline === null) return false;
  return document.getElementById('memory-edit-textarea').value !== _memoryEditBaseline;
}

function readMemoryFile(path) {
  // M12: never silently discard unsaved edits when switching files
  if (path !== currentMemoryPath && isMemoryEditDirty()) {
    showConfirmModal(
      I18n.t('memory.unsavedTitle'),
      I18n.t('memory.unsavedMessage', { path: currentMemoryPath }),
      function () {
        _memoryEditBaseline = null;
        memoryEditorPath = null;
        readMemoryFile(path);
      },
      I18n.t('btn.discard'),
      'btn-danger'
    );
    return;
  }

  currentMemoryPath = path;
  // Update breadcrumb
  document.getElementById('memory-breadcrumb-path').innerHTML = buildBreadcrumb(path);

  // Exit edit mode if active
  cancelMemoryEdit();

  // H3: clear stale content, show a loading state, and hide Edit while the
  // read is in flight so the editor can never open another file's content.
  const requestId = ++_memoryReadRequestId;
  currentMemoryContent = null;
  document.getElementById('memory-edit-btn').style.display = 'none';
  const viewer = document.getElementById('memory-viewer');
  viewer.classList.remove('rendered');
  viewer.innerHTML = '<div class="empty">' + escapeHtml(I18n.t('memory.loading')) + '</div>';

  apiFetch('/api/memory/read?path=' + encodeURIComponent(path)).then((data) => {
    if (requestId !== _memoryReadRequestId) return;
    currentMemoryContent = data.content;
    document.getElementById('memory-edit-btn').style.display = 'inline-block';
    const viewer = document.getElementById('memory-viewer');
    // Render markdown if it's a .md file
    if (path.endsWith('.md')) {
      viewer.innerHTML = '<div class="memory-rendered">' + renderMarkdown(data.content) + '</div>';
      viewer.classList.add('rendered');
    } else {
      viewer.textContent = data.content;
      viewer.classList.remove('rendered');
    }
  }).catch((err) => {
    if (requestId !== _memoryReadRequestId) return;
    currentMemoryContent = null;
    document.getElementById('memory-viewer').innerHTML = '<div class="empty">Error: ' + escapeHtml(err.message) + '</div>';
  });
}

function startMemoryEdit() {
  if (!currentMemoryPath || currentMemoryContent === null) return;
  document.getElementById('memory-viewer').style.display = 'none';
  const editor = document.getElementById('memory-editor');
  editor.style.display = 'flex';
  const textarea = document.getElementById('memory-edit-textarea');
  textarea.value = currentMemoryContent;
  memoryEditorPath = currentMemoryPath;
  _memoryEditBaseline = currentMemoryContent;
  textarea.focus();
}

function cancelMemoryEdit() {
  document.getElementById('memory-viewer').style.display = '';
  document.getElementById('memory-editor').style.display = 'none';
  memoryEditorPath = null;
  _memoryEditBaseline = null;
}

function saveMemoryEdit() {
  // H3: save to the path the editor was opened for, never to whatever file
  // happens to be selected now.
  if (!memoryEditorPath) return;
  if (memoryEditorPath !== currentMemoryPath) {
    showToast(I18n.t('memory.saveMismatch'), 'error');
    return;
  }
  const path = memoryEditorPath;
  const content = document.getElementById('memory-edit-textarea').value;
  apiFetch('/api/memory/write', {
    method: 'POST',
    body: { path: path, content: content },
  }).then(() => {
    showToast(I18n.t('memory.saved', { path: path }), 'success');
    cancelMemoryEdit();
    readMemoryFile(path);
  }).catch((err) => {
    showToast(I18n.t('memory.saveFailed', { message: err.message }), 'error');
  });
}

function buildBreadcrumb(path) {
  const parts = path.split('/');
  let html = '<a data-action="breadcrumb-root" href="#">workspace</a>';
  let current = '';
  for (const part of parts) {
    current += (current ? '/' : '') + part;
    html += ' / <a data-action="breadcrumb-file" data-path="' + escapeAttr(current) + '" href="#">' + escapeHtml(part) + '</a>';
  }
  return html;
}

function searchMemory(query) {
  const normalizedQuery = normalizeSearchQuery(query);
  if (!normalizedQuery) return;

  apiFetch('/api/memory/search', {
    method: 'POST',
    body: { query: normalizedQuery, limit: 20 },
  }).then((data) => {
    const tree = document.getElementById('memory-tree');
    tree.innerHTML = '';
    if (data.results.length === 0) {
      tree.innerHTML = '<div class="tree-item" style="color:var(--text-secondary)">' + escapeHtml(I18n.t('memory.noResults')) + '</div>';
      return;
    }
    for (const result of data.results) {
      const item = document.createElement('div');
      item.className = 'search-result';
      const snippet = snippetAround(result.content, normalizedQuery, 120);
      item.innerHTML = '<div class="path">' + escapeHtml(result.path) + '</div>'
        + '<div class="snippet">' + highlightQuery(snippet, normalizedQuery) + '</div>';
      item.addEventListener('click', () => readMemoryFile(result.path));
      tree.appendChild(item);
    }
  }).catch(() => {});
}

function normalizeSearchQuery(query) {
  return (typeof query === 'string' ? query : '').slice(0, MEMORY_SEARCH_QUERY_MAX_LENGTH);
}

function snippetAround(text, query, len) {
  const normalizedQuery = normalizeSearchQuery(query);
  const lower = text.toLowerCase();
  const idx = lower.indexOf(normalizedQuery.toLowerCase());
  if (idx < 0) return text.substring(0, len);
  const start = Math.max(0, idx - Math.floor(len / 2));
  const end = Math.min(text.length, start + len);
  let s = text.substring(start, end);
  if (start > 0) s = '...' + s;
  if (end < text.length) s = s + '...';
  return s;
}

function highlightQuery(text, query) {
  if (!query) return escapeHtml(text);
  const escaped = escapeHtml(text);
  const normalizedQuery = normalizeSearchQuery(query);
  const queryEscaped = normalizedQuery.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const re = new RegExp('(' + queryEscaped + ')', 'gi');
  return escaped.replace(re, '<mark>$1</mark>');
}
// --- Logs ---

const LOG_MAX_ENTRIES = 2000;
let logsPaused = false;
let logBuffer = []; // buffer while paused
let _deferredLogEntries = [];
let _pendingLogEntries = [];
let _logRenderFrame = null;
let _logFilterFrame = null;

function appendCappedLogEntry(buffer, entry) {
  buffer.push(entry);
  if (buffer.length > LOG_MAX_ENTRIES) buffer.shift();
}

function connectLogSSE() {
  if (logEventSource) logEventSource.close();

  logEventSource = new EventSource('/api/logs/events?token=' + encodeURIComponent(token));

  logEventSource.addEventListener('log', (e) => {
    const entry = JSON.parse(e.data);
    if (logsPaused) {
      appendCappedLogEntry(logBuffer, entry);
      return;
    }
    queueLogEntry(entry);
  });

  logEventSource.onerror = () => {
    // Silent reconnect
  };
}

function currentLogFilters() {
  const levelFilter = document.getElementById('logs-level-filter').value;
  const targetFilter = document.getElementById('logs-target-filter').value.trim().toLowerCase();
  return { levelFilter, targetFilter };
}

function createLogEntryElement(entry, filters) {
  const div = document.createElement('div');
  div.className = 'log-entry level-' + entry.level;
  div.setAttribute('data-level', entry.level);
  div.setAttribute('data-target', entry.target);

  const ts = document.createElement('span');
  ts.className = 'log-ts';
  ts.textContent = entry.timestamp.substring(11, 23);
  div.appendChild(ts);

  const lvl = document.createElement('span');
  lvl.className = 'log-level';
  lvl.textContent = entry.level.padEnd(5);
  div.appendChild(lvl);

  const tgt = document.createElement('span');
  tgt.className = 'log-target';
  tgt.textContent = entry.target;
  div.appendChild(tgt);

  const msg = document.createElement('span');
  msg.className = 'log-msg';
  msg.textContent = entry.message;
  div.appendChild(msg);

  div.addEventListener('click', () => div.classList.toggle('expanded'));

  // Apply current filters as visibility
  const matchesLevel = filters.levelFilter === 'all' || entry.level === filters.levelFilter;
  const matchesTarget = !filters.targetFilter || entry.target.toLowerCase().includes(filters.targetFilter);
  if (!matchesLevel || !matchesTarget) {
    div.style.display = 'none';
  }
  return div;
}

function flushLogEntries() {
  _logRenderFrame = null;
  if (_pendingLogEntries.length === 0) return;

  if (currentTab !== 'logs') {
    for (const entry of _pendingLogEntries) {
      appendCappedLogEntry(_deferredLogEntries, entry);
    }
    _pendingLogEntries = [];
    return;
  }

  const output = document.getElementById('logs-output');
  const entries = _pendingLogEntries;
  _pendingLogEntries = [];
  const filters = currentLogFilters();
  const fragment = document.createDocumentFragment();

  // Events arrive oldest-first; prepend newest-first to preserve current order.
  for (let i = entries.length - 1; i >= 0; i--) {
    fragment.appendChild(createLogEntryElement(entries[i], filters));
  }
  output.prepend(fragment);

  // Cap entries (remove oldest at the bottom)
  while (output.children.length > LOG_MAX_ENTRIES) {
    output.removeChild(output.lastChild);
  }

  // Auto-scroll to top (newest entries are at the top) — but only when the
  // user is already near the top, mirroring the chat view's near-bottom
  // tracking (M4). Scrolling down to read older entries must not be yanked
  // back on every batch.
  if (document.getElementById('logs-autoscroll').checked && _logsStickToTop) {
    output.scrollTop = 0;
  }
}

// M4: track "near top" on the logs view (newest entries prepend at the top).
let _logsStickToTop = true;

document.getElementById('logs-output').addEventListener('scroll', function () {
  _logsStickToTop = this.scrollTop < 40;
});

function queueLogEntry(entry) {
  if (currentTab !== 'logs') {
    appendCappedLogEntry(_deferredLogEntries, entry);
    return;
  }
  appendCappedLogEntry(_pendingLogEntries, entry);
  if (_logRenderFrame !== null) return;
  _logRenderFrame = requestAnimationFrame(flushLogEntries);
}

function queueLogEntries(entries) {
  for (const entry of entries) queueLogEntry(entry);
}

function flushDeferredLogEntries() {
  if (_deferredLogEntries.length === 0) return;
  const entries = _deferredLogEntries;
  _deferredLogEntries = [];
  queueLogEntries(entries);
}

function toggleLogsPause() {
  if (!logsPaused && _logRenderFrame !== null) {
    cancelAnimationFrame(_logRenderFrame);
    _logRenderFrame = null;
    flushLogEntries();
  }
  logsPaused = !logsPaused;
  const btn = document.getElementById('logs-pause-btn');
  btn.textContent = logsPaused ? I18n.t('logs.resume') : I18n.t('logs.pause');

  if (!logsPaused) {
    queueLogEntries(logBuffer);
    logBuffer = [];
  }
}

function clearLogs() {
  showConfirmModal(I18n.t('logs.confirmClear'), '', function() {
    document.getElementById('logs-output').innerHTML = '';
    logBuffer = [];
    _deferredLogEntries = [];
    _pendingLogEntries = [];
    _logsStickToTop = true;
    if (_logRenderFrame !== null) cancelAnimationFrame(_logRenderFrame);
    _logRenderFrame = null;
  }, I18n.t('logs.clear'), 'btn-danger');
}

// Re-apply filters when level or target changes
document.getElementById('logs-level-filter').addEventListener('change', scheduleLogFilters);
// L2: debounce the target filter — it rewrites visibility on every log entry
let _logTargetFilterDebounce = null;
document.getElementById('logs-target-filter').addEventListener('input', () => {
  clearTimeout(_logTargetFilterDebounce);
  _logTargetFilterDebounce = setTimeout(scheduleLogFilters, 150);
});

function scheduleLogFilters() {
  if (_logFilterFrame !== null) return;
  _logFilterFrame = requestAnimationFrame(() => {
    _logFilterFrame = null;
    applyLogFilters();
  });
}

function applyLogFilters() {
  const { levelFilter, targetFilter } = currentLogFilters();
  const entries = document.querySelectorAll('#logs-output .log-entry');
  for (const el of entries) {
    const matchesLevel = levelFilter === 'all' || el.getAttribute('data-level') === levelFilter;
    const matchesTarget = !targetFilter || el.getAttribute('data-target').toLowerCase().includes(targetFilter);
    el.style.display = (matchesLevel && matchesTarget) ? '' : 'none';
  }
}

// --- Server-side log level control ---

function setServerLogLevel(level) {
  apiFetch('/api/logs/level', {
    method: 'PUT',
    body: { level },
  })
    .then(data => {
      document.getElementById('logs-server-level').value = data.level;
    })
    .catch(err => console.error('Failed to set server log level:', err));
}

function loadServerLogLevel() {
  apiFetch('/api/logs/level')
    .then(data => {
      document.getElementById('logs-server-level').value = data.level;
    })
    .catch(() => {}); // ignore if not available
}

// --- Extensions ---

var kindLabels = { 'wasm_channel': 'Channel', 'wasm_tool': 'Tool', 'mcp_server': 'MCP' };

function loadExtensions() {
  const extList = document.getElementById('extensions-list');
  const wasmList = document.getElementById('available-wasm-list');
  extList.innerHTML = renderCardsSkeleton(3);

  // Fetch extensions and registry in parallel
  Promise.all([
    apiFetch('/api/extensions').catch(() => ({ extensions: [] })),
    apiFetch('/api/extensions/registry').catch(function(err) { console.warn('registry fetch failed:', err); return { entries: [] }; }),
  ]).then(([extData, registryData]) => {
    // Render installed extensions (exclude wasm_channel and mcp_server — shown in their own tabs)
    var nonChannelExts = extData.extensions.filter(function(e) {
      return e.kind !== 'wasm_channel' && e.kind !== 'mcp_server';
    });
    if (nonChannelExts.length === 0) {
      extList.innerHTML = '<div class="empty-state">' + I18n.t('extensions.noInstalled') + '</div>';
    } else {
      extList.innerHTML = '';
      for (const ext of nonChannelExts) {
        extList.appendChild(renderExtensionCard(ext));
      }
    }

    // Available extensions (exclude MCP servers and channels — they have their own tabs)
    var wasmEntries = registryData.entries.filter(function(e) {
      return e.kind !== 'mcp_server' && e.kind !== 'wasm_channel' && e.kind !== 'channel' && !e.installed;
    });

    var wasmSection = document.getElementById('available-wasm-section');
    if (wasmEntries.length === 0) {
      if (wasmSection) wasmSection.style.display = 'none';
    } else {
      if (wasmSection) wasmSection.style.display = '';
      wasmList.innerHTML = '';
      for (const entry of wasmEntries) {
        wasmList.appendChild(renderAvailableExtensionCard(entry));
      }
    }

  });
}

function renderAvailableExtensionCard(entry) {
  const card = document.createElement('div');
  card.className = 'ext-card ext-available';

  const header = document.createElement('div');
  header.className = 'ext-header';

  const name = document.createElement('span');
  name.className = 'ext-name';
  name.textContent = entry.display_name;
  header.appendChild(name);

  const kind = document.createElement('span');
  kind.className = 'ext-kind kind-' + entry.kind;
  kind.textContent = kindLabels[entry.kind] || entry.kind;
  header.appendChild(kind);

  if (entry.version) {
    const ver = document.createElement('span');
    ver.className = 'ext-version';
    ver.textContent = 'v' + entry.version;
    header.appendChild(ver);
  }

  card.appendChild(header);

  const desc = document.createElement('div');
  desc.className = 'ext-desc';
  desc.textContent = entry.description;
  card.appendChild(desc);

  if (entry.keywords && entry.keywords.length > 0) {
    const kw = document.createElement('div');
    kw.className = 'ext-keywords';
    kw.textContent = entry.keywords.join(', ');
    card.appendChild(kw);
  }

  const actions = document.createElement('div');
  actions.className = 'ext-actions';

  const installBtn = document.createElement('button');
  installBtn.className = 'btn-ext install';
  installBtn.textContent = I18n.t('extensions.install');
  installBtn.addEventListener('click', function() {
    installBtn.disabled = true;
    installBtn.textContent = I18n.t('extensions.installing');
    apiFetch('/api/extensions/install', {
      method: 'POST',
      body: { name: entry.name, kind: entry.kind },
    }).then(function(res) {
      if (res.success) {
        showToast(I18n.t('extensions.installedSuccess', {name: entry.display_name}), 'success');
        // OAuth popup if auth started during install (builtin creds)
        if (res.auth_url) {
          showAuthCard({
            extension_name: entry.name,
            auth_url: res.auth_url,
          });
          showToast('Opening authentication for ' + entry.display_name, 'info');
          openOAuthUrl(res.auth_url);
        }
        refreshCurrentSettingsTab();
        // Auto-open configure for WASM channels
        if (entry.kind === 'wasm_channel') {
          showConfigureModal(entry.name);
        }
      } else {
        showToast('Install: ' + (res.message || 'unknown error'), 'error');
        refreshCurrentSettingsTab();
      }
    }).catch(function(err) {
      showToast('Install failed: ' + err.message, 'error');
      refreshCurrentSettingsTab();
    });
  });
  actions.appendChild(installBtn);

  card.appendChild(actions);
  return card;
}

function renderMcpServerCard(entry, installedExt) {
  var card = document.createElement('div');
  card.className = 'ext-card' + (installedExt ? '' : ' ext-available');

  var header = document.createElement('div');
  header.className = 'ext-header';

  var name = document.createElement('span');
  name.className = 'ext-name';
  name.textContent = entry.display_name;
  header.appendChild(name);

  var kind = document.createElement('span');
  kind.className = 'ext-kind kind-mcp_server';
  kind.textContent = kindLabels['mcp_server'] || 'mcp_server';
  header.appendChild(kind);

  if (installedExt) {
    if (installedExt.placement !== 'job_worker') {
      var authDot = document.createElement('span');
      authDot.className = 'ext-auth-dot ' + (installedExt.authenticated ? 'authed' : 'unauthed');
      authDot.title = installedExt.authenticated ? 'Authenticated' : 'Not authenticated';
      header.appendChild(authDot);
    }

    var placement = document.createElement('span');
    placement.className = 'ext-kind';
    placement.textContent = installedExt.placement === 'job_worker' ? 'Job worker' : 'Host';
    header.appendChild(placement);
  }

  card.appendChild(header);

  var desc = document.createElement('div');
  desc.className = 'ext-desc';
  desc.textContent = entry.description;
  card.appendChild(desc);

  if (installedExt && installedExt.transport) {
    var endpoint = document.createElement('div');
    endpoint.className = 'ext-url';
    endpoint.textContent = installedExt.url ||
      (installedExt.transport + (installedExt.command ? ': ' + installedExt.command : ''));
    endpoint.title = endpoint.textContent;
    card.appendChild(endpoint);
  }

  if (installedExt && installedExt.activation_error) {
    var errorDiv = document.createElement('div');
    errorDiv.className = 'ext-error';
    errorDiv.textContent = installedExt.activation_error;
    card.appendChild(errorDiv);
  }

  var actions = document.createElement('div');
  actions.className = 'ext-actions';

  if (installedExt) {
    if (installedExt.placement === 'job_worker') {
      var workerLabel = document.createElement('span');
      workerLabel.className = 'ext-active-label' + (installedExt.enabled === false ? ' inactive' : '');
      workerLabel.textContent = installedExt.enabled === false
        ? 'Not eligible for jobs'
        : 'Eligible for future jobs';
      actions.appendChild(workerLabel);
      var workerToggleBtn = document.createElement('button');
      workerToggleBtn.className = installedExt.enabled === false ? 'btn-ext activate' : 'btn-ext deactivate';
      workerToggleBtn.textContent = installedExt.enabled === false
        ? I18n.t('common.activate')
        : I18n.t('common.deactivate');
      workerToggleBtn.addEventListener('click', function() {
        if (installedExt.enabled === false) activateExtension(installedExt.name);
        else deactivateExtension(installedExt.name);
      });
      actions.appendChild(workerToggleBtn);
    } else if (installedExt.recovering) {
      var recoveringLabel = document.createElement('span');
      recoveringLabel.className = 'ext-active-label inactive';
      recoveringLabel.textContent = I18n.t('ext.recovering');
      actions.appendChild(recoveringLabel);
      var recoveringDeactivateBtn = document.createElement('button');
      recoveringDeactivateBtn.className = 'btn-ext deactivate';
      recoveringDeactivateBtn.textContent = I18n.t('common.deactivate');
      recoveringDeactivateBtn.addEventListener('click', function() { deactivateExtension(installedExt.name); });
      actions.appendChild(recoveringDeactivateBtn);
    } else if (!installedExt.active) {
      var inactiveLabel = document.createElement('span');
      inactiveLabel.className = 'ext-active-label inactive';
      inactiveLabel.textContent = installedExt.enabled === false
        ? I18n.t('ext.inactive')
        : I18n.t('status.installed');
      actions.appendChild(inactiveLabel);
      var activateBtn = document.createElement('button');
      activateBtn.className = 'btn-ext activate';
      activateBtn.textContent = I18n.t('common.activate');
      activateBtn.addEventListener('click', function() { activateExtension(installedExt.name); });
      actions.appendChild(activateBtn);
    } else {
      var activeLabel = document.createElement('span');
      activeLabel.className = 'ext-active-label';
      activeLabel.textContent = I18n.t('ext.active');
      actions.appendChild(activeLabel);
      var deactivateBtn = document.createElement('button');
      deactivateBtn.className = 'btn-ext deactivate';
      deactivateBtn.textContent = I18n.t('common.deactivate');
      deactivateBtn.addEventListener('click', function() { deactivateExtension(installedExt.name); });
      actions.appendChild(deactivateBtn);
    }
    if (installedExt.needs_setup || (installedExt.has_auth && installedExt.authenticated)) {
      var configBtn = document.createElement('button');
      configBtn.className = 'btn-ext configure';
      configBtn.textContent = installedExt.authenticated ? I18n.t('ext.reconfigure') : I18n.t('ext.configure');
      configBtn.addEventListener('click', function() { showConfigureModal(installedExt.name); });
      actions.appendChild(configBtn);
    }
    var removeBtn = document.createElement('button');
    removeBtn.className = 'btn-ext remove';
    removeBtn.textContent = I18n.t('ext.remove');
    removeBtn.addEventListener('click', function() { removeExtension(installedExt.name); });
    actions.appendChild(removeBtn);
  } else {
    var installBtn = document.createElement('button');
    installBtn.className = 'btn-ext install';
    installBtn.textContent = I18n.t('ext.install');
    installBtn.addEventListener('click', function() {
      installBtn.disabled = true;
      installBtn.textContent = I18n.t('ext.installing');
      apiFetch('/api/extensions/install', {
        method: 'POST',
        body: { name: entry.name, kind: entry.kind },
      }).then(function(res) {
        if (res.success) {
          showToast(I18n.t('extensions.installedSuccess', { name: entry.display_name }), 'success');
        } else {
          showToast(I18n.t('ext.install') + ': ' + (res.message || 'unknown error'), 'error');
        }
        loadMcpServers();
      }).catch(function(err) {
        showToast(I18n.t('ext.installFailed', { message: err.message }), 'error');
        loadMcpServers();
      });
    });
    actions.appendChild(installBtn);
  }

  card.appendChild(actions);
  return card;
}

function createReconfigureButton(extName) {
  var btn = document.createElement('button');
  btn.className = 'btn-ext configure';
  btn.textContent = I18n.t('ext.reconfigure');
  btn.addEventListener('click', function() { showConfigureModal(extName); });
  return btn;
}

function renderExtensionCard(ext) {
  const card = document.createElement('div');
  var stateClass = 'state-inactive';
  if (ext.kind === 'wasm_channel') {
    var s = ext.activation_status || 'installed';
    if (s === 'active') stateClass = 'state-active';
    else if (s === 'failed') stateClass = 'state-error';
    else if (s === 'pairing') stateClass = 'state-pairing';
  } else if (ext.active) {
    stateClass = 'state-active';
  }
  card.className = 'ext-card ' + stateClass;

  const header = document.createElement('div');
  header.className = 'ext-header';

  const name = document.createElement('span');
  name.className = 'ext-name';
  name.textContent = ext.display_name || ext.name;
  header.appendChild(name);

  const kind = document.createElement('span');
  kind.className = 'ext-kind kind-' + ext.kind;
  kind.textContent = kindLabels[ext.kind] || ext.kind;
  header.appendChild(kind);

  if (ext.version) {
    const ver = document.createElement('span');
    ver.className = 'ext-version';
    ver.textContent = 'v' + ext.version;
    header.appendChild(ver);
  }

  // Auth dot only for non-WASM-channel extensions (channels use the stepper instead)
  if (ext.kind !== 'wasm_channel') {
    const authDot = document.createElement('span');
    authDot.className = 'ext-auth-dot ' + (ext.authenticated ? 'authed' : 'unauthed');
    authDot.title = ext.authenticated ? 'Authenticated' : 'Not authenticated';
    header.appendChild(authDot);
  }

  card.appendChild(header);

  // WASM channels get a progress stepper
  if (ext.kind === 'wasm_channel') {
    card.appendChild(renderWasmChannelStepper(ext));
  }

  if (ext.description) {
    const desc = document.createElement('div');
    desc.className = 'ext-desc';
    desc.textContent = ext.description;
    card.appendChild(desc);
  }

  if (ext.url) {
    const url = document.createElement('div');
    url.className = 'ext-url';
    url.textContent = ext.url;
    url.title = ext.url;
    card.appendChild(url);
  } else if (ext.kind === 'mcp_server' && ext.transport) {
    const endpoint = document.createElement('div');
    endpoint.className = 'ext-url';
    endpoint.textContent = ext.transport + (ext.command ? ': ' + ext.command : '');
    endpoint.title = endpoint.textContent;
    card.appendChild(endpoint);
  }

  if (ext.tools && ext.tools.length > 0) {
    const tools = document.createElement('div');
    tools.className = 'ext-tools';
    tools.textContent = 'Tools: ' + ext.tools.join(', ');
    card.appendChild(tools);
  }

  // Show terminal activation/recovery errors.
  if ((ext.kind === 'wasm_channel' || ext.kind === 'mcp_server') && ext.activation_error) {
    const errorDiv = document.createElement('div');
    errorDiv.className = 'ext-error';
    errorDiv.textContent = ext.activation_error;
    card.appendChild(errorDiv);
  }


  const actions = document.createElement('div');
  actions.className = 'ext-actions';

  if (ext.kind === 'wasm_channel') {
    // WASM channels: state-based buttons (no generic Activate)
    var status = ext.activation_status || 'installed';
    if (status === 'active') {
      var activeLabel = document.createElement('span');
      activeLabel.className = 'ext-active-label';
      activeLabel.textContent = I18n.t('ext.active');
      actions.appendChild(activeLabel);
      actions.appendChild(createReconfigureButton(ext.name));
    } else if (status === 'pairing') {
      var pairingLabel = document.createElement('span');
      pairingLabel.className = 'ext-pairing-label';
      pairingLabel.textContent = I18n.t('status.awaitingPairing');
      actions.appendChild(pairingLabel);
      actions.appendChild(createReconfigureButton(ext.name));
    } else if (status === 'failed') {
      actions.appendChild(createReconfigureButton(ext.name));
    } else {
      // installed or configured: show Setup button
      var setupBtn = document.createElement('button');
      setupBtn.className = 'btn-ext configure';
      setupBtn.textContent = I18n.t('ext.setup');
      setupBtn.addEventListener('click', function() { showConfigureModal(ext.name); });
      actions.appendChild(setupBtn);
    }
  } else {
    // WASM tools / MCP servers
    const activeLabel = document.createElement('span');
    activeLabel.className = 'ext-active-label';
    activeLabel.textContent = ext.recovering
      ? I18n.t('ext.recovering')
      : (ext.active
        ? I18n.t('ext.active')
        : (ext.kind === 'mcp_server' && ext.enabled === false
          ? I18n.t('ext.inactive')
          : I18n.t('status.installed')));
    if (!ext.active) activeLabel.classList.add('inactive');
    actions.appendChild(activeLabel);

    // MCP servers and channel-relay extensions may be installed but inactive — show Activate button
    if ((ext.kind === 'mcp_server' || ext.kind === 'channel_relay') && !ext.active && !ext.recovering) {
      const activateBtn = document.createElement('button');
      activateBtn.className = 'btn-ext activate';
      activateBtn.textContent = I18n.t('common.activate');
      activateBtn.addEventListener('click', () => activateExtension(ext.name));
      actions.appendChild(activateBtn);
    }

    if (ext.kind === 'mcp_server' && (ext.active || ext.recovering)) {
      const deactivateBtn = document.createElement('button');
      deactivateBtn.className = 'btn-ext deactivate';
      deactivateBtn.textContent = I18n.t('common.deactivate');
      deactivateBtn.addEventListener('click', () => deactivateExtension(ext.name));
      actions.appendChild(deactivateBtn);
    }

    // Show Configure/Reconfigure button when there are secrets to enter.
    // Skip when has_auth is true but needs_setup is false and not yet authenticated —
    // this means OAuth credentials resolve automatically (builtin/env) and the user
    // just needs to complete the OAuth flow, not fill in a config form.
    if (ext.needs_setup || (ext.has_auth && ext.authenticated)) {
      const configBtn = document.createElement('button');
      configBtn.className = 'btn-ext configure';
      configBtn.textContent = ext.authenticated ? I18n.t('ext.reconfigure') : I18n.t('ext.configure');
      configBtn.addEventListener('click', () => showConfigureModal(ext.name));
      actions.appendChild(configBtn);
    }
  }

  const removeBtn = document.createElement('button');
  removeBtn.className = 'btn-ext remove';
  removeBtn.textContent = I18n.t('ext.remove');
  removeBtn.addEventListener('click', () => removeExtension(ext.name));
  actions.appendChild(removeBtn);

  card.appendChild(actions);

  // For WASM channels, check for pending pairing requests.
  if (ext.kind === 'wasm_channel') {
    const pairingSection = document.createElement('div');
    pairingSection.className = 'ext-pairing';
    pairingSection.setAttribute('data-channel', ext.name);
    card.appendChild(pairingSection);
    loadPairingRequests(ext.name, pairingSection);
  }

  return card;
}

function refreshCurrentSettingsTab() {
  if (currentSettingsSubtab === 'extensions') loadExtensions();
  if (currentSettingsSubtab === 'channels') loadChannelsStatus();
  if (currentSettingsSubtab === 'mcp') loadMcpServers();
}

function activateExtension(name) {
  apiFetch('/api/extensions/' + encodeURIComponent(name) + '/activate', { method: 'POST' })
    .then((res) => {
      if (res.success) {
        // Even on success, the tool may need OAuth (e.g., WASM loaded but no token yet)
        if (res.auth_url) {
          showAuthCard({
            extension_name: name,
            auth_url: res.auth_url,
          });
          showToast('Opening authentication for ' + name, 'info');
          openOAuthUrl(res.auth_url);
        }
        refreshCurrentSettingsTab();
        return;
      }

      if (res.auth_url) {
        showAuthCard({
          extension_name: name,
          auth_url: res.auth_url,
        });
        showToast('Opening authentication for ' + name, 'info');
        openOAuthUrl(res.auth_url);
      } else if (res.awaiting_token) {
        showConfigureModal(name);
      } else {
        showToast('Activate failed: ' + res.message, 'error');
      }
      refreshCurrentSettingsTab();
    })
    .catch((err) => showToast('Activate failed: ' + err.message, 'error'));
}

function deactivateExtension(name) {
  apiFetch('/api/extensions/' + encodeURIComponent(name) + '/deactivate', { method: 'POST' })
    .then((res) => {
      if (res.success) {
        showToast(I18n.t('mcp.deactivated', { name: name }), 'success');
      } else {
        showToast(I18n.t('mcp.deactivateFailed', { message: res.message }), 'error');
      }
      refreshCurrentSettingsTab();
    })
    .catch((err) => {
      showToast(I18n.t('mcp.deactivateFailed', { message: err.message }), 'error');
    });
}

function removeExtension(name) {
  showConfirmModal(I18n.t('ext.confirmRemove', { name: name }), '', function() {
    apiFetch('/api/extensions/' + encodeURIComponent(name) + '/remove', { method: 'POST' })
      .then((res) => {
        if (!res.success) {
          showToast(I18n.t('ext.removeFailed', { message: res.message }), 'error');
        } else {
          showToast(I18n.t('ext.removed', { name: name }), 'success');
        }
        refreshCurrentSettingsTab();
      })
      .catch((err) => showToast(I18n.t('ext.removeFailed', { message: err.message }), 'error'));
  }, I18n.t('common.remove'), 'btn-danger');
}

function showConfigureModal(name) {
  apiFetch('/api/extensions/' + encodeURIComponent(name) + '/setup')
    .then((setup) => {
      const secrets = Array.isArray(setup.secrets) ? setup.secrets : [];
      const setupFields = Array.isArray(setup.fields) ? setup.fields : [];
      if (secrets.length === 0 && setupFields.length === 0) {
        showToast('No configuration needed for ' + name, 'info');
        return;
      }
      renderConfigureModal(name, secrets, setupFields);
    })
    .catch((err) => showToast('Failed to load setup: ' + err.message, 'error'));
}

function renderConfigureModal(name, secrets, setupFields) {
  closeConfigureModal();
  const overlay = document.createElement('div');
  overlay.className = 'configure-overlay';
  overlay.setAttribute('data-extension-name', name);
  overlay.addEventListener('click', (e) => {
    if (e.target !== overlay) return;
    closeConfigureModal();
  });

  const modal = document.createElement('div');
  modal.className = 'configure-modal';

  const header = document.createElement('h3');
  header.textContent = I18n.t('config.title', { name: name });
  modal.appendChild(header);

  const form = document.createElement('div');
  form.className = 'configure-form';

  const fields = [];
  for (const secret of secrets) {
    const field = document.createElement('div');
    field.className = 'configure-field';
    field.dataset.secretName = secret.name;

    const label = document.createElement('label');
    label.textContent = secret.prompt;
    if (secret.optional) {
      const opt = document.createElement('span');
      opt.className = 'field-optional';
      opt.textContent = I18n.t('config.optional');
      label.appendChild(opt);
    }
    field.appendChild(label);

    const inputRow = document.createElement('div');
    inputRow.className = 'configure-input-row';

    const input = document.createElement('input');
    input.type = 'password';
    input.name = secret.name;
    input.placeholder = secret.provided ? I18n.t('config.alreadySet') : '';
    input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') submitConfigureModal(name, fields);
    });
    inputRow.appendChild(input);

    if (secret.provided) {
      const badge = document.createElement('span');
      badge.className = 'field-provided';
      badge.textContent = '\u2713';
      badge.title = I18n.t('config.alreadyConfigured');
      inputRow.appendChild(badge);
    }
    if (secret.auto_generate && !secret.provided) {
      const hint = document.createElement('span');
      hint.className = 'field-autogen';
      hint.textContent = I18n.t('config.autoGenerate');
      inputRow.appendChild(hint);
    }

    field.appendChild(inputRow);
    form.appendChild(field);
    fields.push({ kind: 'secret', name: secret.name, input: input });
  }

  for (const setupField of setupFields) {
    const field = document.createElement('div');
    field.className = 'configure-field';

    const label = document.createElement('label');
    label.textContent = setupField.prompt;
    if (setupField.optional) {
      const opt = document.createElement('span');
      opt.className = 'field-optional';
      opt.textContent = I18n.t('config.optional');
      label.appendChild(opt);
    }
    field.appendChild(label);

    const inputRow = document.createElement('div');
    inputRow.className = 'configure-input-row';

    const input = document.createElement('input');
    input.type = setupField.input_type === 'password' ? 'password' : 'text';
    input.name = setupField.name;
    input.placeholder = setupField.provided ? I18n.t('config.alreadySet') : '';
    input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') submitConfigureModal(name, fields);
    });
    inputRow.appendChild(input);

    if (setupField.provided) {
      const badge = document.createElement('span');
      badge.className = 'field-provided';
      badge.textContent = '\u2713';
      badge.title = I18n.t('config.alreadyConfigured');
      inputRow.appendChild(badge);
    }

    field.appendChild(inputRow);
    form.appendChild(field);
    fields.push({ kind: 'field', name: setupField.name, input: input });
  }

  modal.appendChild(form);

  const error = document.createElement('div');
  error.className = 'configure-inline-error';
  error.style.display = 'none';
  modal.appendChild(error);

  const status = document.createElement('div');
  status.className = 'configure-inline-status';
  status.style.display = 'none';
  modal.appendChild(status);

  const actions = document.createElement('div');
  actions.className = 'configure-actions';

  const submitBtn = document.createElement('button');
  submitBtn.className = 'btn-ext activate';
  submitBtn.textContent = I18n.t('config.save');
  submitBtn.addEventListener('click', () => submitConfigureModal(name, fields));
  actions.appendChild(submitBtn);

  const cancelBtn = document.createElement('button');
  cancelBtn.className = 'btn-ext remove';
  cancelBtn.textContent = I18n.t('config.cancel');
  cancelBtn.addEventListener('click', closeConfigureModal);
  actions.appendChild(cancelBtn);

  modal.appendChild(actions);
  overlay.appendChild(modal);
  document.body.appendChild(overlay);

  if (fields.length > 0) fields[0].input.focus();
}

function setConfigureInlineError(overlay, message) {
  const error = overlay && overlay.querySelector('.configure-inline-error');
  if (!error) return;
  error.textContent = message || '';
  error.style.display = message ? 'block' : 'none';
}

function clearConfigureInlineError(overlay) {
  setConfigureInlineError(overlay, '');
}

function submitConfigureModal(name, fields, options) {
  options = options || {};
  const secrets = {};
  const setupFields = {};
  for (const f of fields) {
    const value = f.input.value.trim();
    if (!value) {
      continue;
    }
    if (f.kind === 'secret') {
      secrets[f.name] = value;
    } else {
      setupFields[f.name] = value;
    }
  }

  const overlay = getConfigureOverlay(name) || document.querySelector('.configure-overlay');
  clearConfigureInlineError(overlay);

  // Disable buttons to prevent double-submit
  var btns = overlay ? overlay.querySelectorAll('.configure-actions button') : [];
  btns.forEach(function(b) { b.disabled = true; });

  apiFetch('/api/extensions/' + encodeURIComponent(name) + '/setup', {
    method: 'POST',
    body: { secrets, fields: setupFields },
  })
    .then((res) => {
      if (res.success) {
        closeConfigureModal();
        if (res.auth_url) {
          showAuthCard({
            extension_name: name,
            auth_url: res.auth_url,
          });
          showToast('Opening OAuth authorization for ' + name, 'info');
          openOAuthUrl(res.auth_url);
          refreshCurrentSettingsTab();
        } else if (res.needs_restart) {
          showToast('Configured ' + name + '. Restart LunarWing to apply all changes.', 'info');
        }
        // For non-OAuth success: the server always broadcasts auth_completed SSE,
        // which will show the toast and refresh extensions — no need to do it here too.
      } else {
        // Keep modal open so the user can correct their input and retry.
        btns.forEach(function(b) { b.disabled = false; });
        setConfigureInlineError(overlay, res.message || 'Configuration failed');
        showToast(res.message || 'Configuration failed', 'error');
      }
    })
    .catch((err) => {
      btns.forEach(function(b) { b.disabled = false; });
      setConfigureInlineError(overlay, 'Configuration failed: ' + err.message);
      showToast('Configuration failed: ' + err.message, 'error');
    });
}

function closeConfigureModal(extensionName) {
  if (typeof extensionName !== 'string') extensionName = null;
  const existing = getConfigureOverlay(extensionName);
  if (existing) existing.remove();
  if (!document.querySelector('.configure-overlay') && !document.querySelector('.auth-card')) {
    setAuthFlowPending(false);
    enableChatInput();
  }
}

// Validate that a server-supplied OAuth URL is HTTPS before opening a popup.
// Rejects javascript:, data:, and other non-HTTPS schemes to prevent URL-injection.
// Uses the URL constructor to safely parse and validate the scheme, which also
// handles non-string values (objects, null, etc.) that would throw on .startsWith().
function openOAuthUrl(url) {
  let parsed;
  try {
    parsed = new URL(url);
    if (parsed.protocol !== 'https:') {
      throw new Error('non-HTTPS protocol: ' + parsed.protocol);
    }
  } catch (e) {
    console.warn('Blocked invalid/non-HTTPS OAuth URL:', url, e.message);
    showToast('Invalid OAuth URL returned by server', 'error');
    return;
  }
  window.open(parsed.href, '_blank', 'width=600,height=700');
}

// --- Pairing ---

function loadPairingRequests(channel, container) {
  apiFetch('/api/pairing/' + encodeURIComponent(channel))
    .then(data => {
      container.innerHTML = '';
      if (!data.requests || data.requests.length === 0) return;

      const heading = document.createElement('div');
      heading.className = 'pairing-heading';
      heading.textContent = 'Pending pairing requests';
      container.appendChild(heading);

      data.requests.forEach(req => {
        const row = document.createElement('div');
        row.className = 'pairing-row';

        const code = document.createElement('span');
        code.className = 'pairing-code';
        code.textContent = req.code;
        row.appendChild(code);

        const sender = document.createElement('span');
        sender.className = 'pairing-sender';
        sender.textContent = 'from ' + req.sender_id;
        row.appendChild(sender);

        const btn = document.createElement('button');
        btn.className = 'btn-ext activate';
        btn.textContent = 'Approve';
        btn.addEventListener('click', () => approvePairing(channel, req.code, container));
        row.appendChild(btn);

        container.appendChild(row);
      });
    })
    .catch(() => {});
}

function approvePairing(channel, code, container) {
  apiFetch('/api/pairing/' + encodeURIComponent(channel) + '/approve', {
    method: 'POST',
    body: { code },
  }).then(res => {
    if (res.success) {
      showToast(res.message || 'Pairing approved', 'success');
      refreshCurrentSettingsTab();
    } else {
      showToast(res.message || 'Approve failed', 'error');
    }
  }).catch(err => showToast('Error: ' + err.message, 'error'));
}

function refreshPairingRequests() {
  document.querySelectorAll('.ext-pairing[data-channel]').forEach(function(el) {
    loadPairingRequests(el.getAttribute('data-channel'), el);
  });
}

function startPairingPoll() {
  stopPairingPoll();
  pairingPollInterval = setInterval(function() {
    if (document.hidden) return; // L7: no background polling in hidden tabs
    refreshPairingRequests();
  }, 10000);
}

function stopPairingPoll() {
  if (pairingPollInterval) {
    clearInterval(pairingPollInterval);
    pairingPollInterval = null;
  }
}

// L7: skip poll ticks while the tab is hidden and refresh once when the
// user comes back, instead of polling a backgrounded tab forever.
document.addEventListener('visibilitychange', () => {
  if (document.hidden) return;
  if (gatewayStatusInterval) fetchGatewayStatus();
  if (pairingPollInterval) refreshPairingRequests();
});

// --- WASM channel stepper ---

function renderWasmChannelStepper(ext) {
  var stepper = document.createElement('div');
  stepper.className = 'ext-stepper';

  var status = ext.activation_status || 'installed';

  var steps = [
    { label: 'Installed', key: 'installed' },
    { label: 'Configured', key: 'configured' },
    { label: status === 'pairing' ? 'Awaiting Pairing' : 'Active', key: 'active' },
  ];

  var reachedIdx;
  if (status === 'active') reachedIdx = 2;
  else if (status === 'pairing') reachedIdx = 2;
  else if (status === 'failed') reachedIdx = 2;
  else if (status === 'configured') reachedIdx = 1;
  else reachedIdx = 0;

  for (var i = 0; i < steps.length; i++) {
    if (i > 0) {
      var connector = document.createElement('div');
      connector.className = 'stepper-connector' + (i <= reachedIdx ? ' completed' : '');
      stepper.appendChild(connector);
    }

    var step = document.createElement('div');
    var stepState;
    if (i < reachedIdx) {
      stepState = 'completed';
    } else if (i === reachedIdx) {
      if (status === 'failed') {
        stepState = 'failed';
      } else if (status === 'pairing') {
        stepState = 'in-progress';
      } else if (status === 'active' || status === 'configured' || status === 'installed') {
        stepState = 'completed';
      } else {
        stepState = 'pending';
      }
    } else {
      stepState = 'pending';
    }
    step.className = 'stepper-step ' + stepState;

    var circle = document.createElement('span');
    circle.className = 'stepper-circle';
    if (stepState === 'completed') circle.textContent = '\u2713';
    else if (stepState === 'failed') circle.textContent = '\u2717';
    step.appendChild(circle);

    var label = document.createElement('span');
    label.className = 'stepper-label';
    label.textContent = steps[i].label;
    step.appendChild(label);

    stepper.appendChild(step);
  }

  return stepper;
}

// --- Jobs ---

let currentJobId = null;
let currentJobSubTab = 'overview';
let jobFilesTreeState = null;

function loadJobs() {
  currentJobId = null;
  activityView = null;
  jobFilesTreeState = null;

  // Rebuild DOM if renderJobDetail() destroyed it (it wipes .jobs-container innerHTML).
  const container = document.querySelector('.jobs-container');
  if (!document.getElementById('jobs-summary')) {
    container.innerHTML =
      '<div class="jobs-summary" id="jobs-summary"></div>'
      + '<div class="table-scroll">'
      + '<table class="jobs-table" id="jobs-table"><thead><tr>'
      + '<th>' + escapeHtml(I18n.t('jobs.id')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('jobs.title')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('jobs.status')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('jobs.mode')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('jobs.created')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('jobs.actions')) + '</th>'
      + '</tr></thead><tbody id="jobs-tbody"></tbody></table>'
      + '</div>'
      + '<div class="empty-state" id="jobs-empty" style="display:none">'
      + escapeHtml(I18n.t('jobs.empty')) + '</div>';
  }

  Promise.all([
    apiFetch('/api/jobs/summary'),
    apiFetch('/api/jobs'),
  ]).then(([summary, jobList]) => {
    renderJobsSummary(summary);
    renderJobsList(jobList.jobs);
  }).catch(() => {});
}

function renderJobsSummary(s) {
  document.getElementById('jobs-summary').innerHTML = ''
    + summaryCard(I18n.t('jobs.summary.total'), s.total, '')
    + summaryCard(I18n.t('jobs.summary.inProgress'), s.in_progress, 'active')
    + summaryCard(I18n.t('jobs.summary.completed'), s.completed, 'completed')
    + summaryCard(I18n.t('jobs.summary.failed'), s.failed, 'failed')
    + summaryCard(I18n.t('jobs.summary.stuck'), s.stuck, 'stuck');
}

function summaryCard(label, count, cls) {
  return '<div class="summary-card ' + cls + '">'
    + '<div class="count">' + count + '</div>'
    + '<div class="label">' + label + '</div>'
    + '</div>';
}

function renderJobsList(jobs) {
  const tbody = document.getElementById('jobs-tbody');
  const empty = document.getElementById('jobs-empty');

  if (jobs.length === 0) {
    tbody.innerHTML = '';
    empty.style.display = 'block';
    return;
  }

  empty.style.display = 'none';
  tbody.innerHTML = jobs.map((job) => {
    const shortId = job.id.substring(0, 8);
    const stateClass = job.state.replace(' ', '_');

    let actionBtns = '';
    if (job.state === 'pending' || job.state === 'in_progress') {
      actionBtns = '<button class="btn-cancel" data-action="cancel-job" data-id="' + escapeAttr(job.id) + '">Cancel</button>';
    }
    // Retry is only shown in the detail view where can_restart is available.

    return '<tr class="job-row" data-action="open-job" data-id="' + escapeAttr(job.id) + '">'
      + '<td title="' + escapeAttr(job.id) + '">' + shortId + '</td>'
      + '<td>' + escapeHtml(job.title) + '</td>'
      + '<td><span class="badge ' + stateClass + '">' + escapeHtml(job.state) + '</span></td>'
      + '<td>' + escapeHtml(job.job_mode || job.worker_name || '-') + '</td>'
      + '<td>' + formatDate(job.created_at) + '</td>'
      + '<td>' + actionBtns + '</td>'
      + '</tr>';
  }).join('');
}

function cancelJob(jobId) {
  showConfirmModal(I18n.t('jobs.confirmCancel'), '', function() {
    apiFetch('/api/jobs/' + jobId + '/cancel', { method: 'POST' })
      .then(() => {
        showToast(I18n.t('jobs.cancelled'), 'success');
        if (currentJobId) openJobDetail(currentJobId);
        else loadJobs();
      })
      .catch((err) => {
        showToast(I18n.t('jobs.cancelFailed', { message: err.message }), 'error');
      });
  }, I18n.t('btn.confirm'), 'btn-danger');
}

function restartJob(jobId) {
  apiFetch('/api/jobs/' + jobId + '/restart', { method: 'POST' })
    .then((res) => {
      showToast('Job restarted as ' + (res.new_job_id || '').substring(0, 8), 'success');
    })
    .catch((err) => {
      showToast('Failed to restart job: ' + err.message, 'error');
    })
    .finally(() => {
      loadJobs();
    });
}

let jobDetailRequestSeq = 0;

function openJobDetail(jobId) {
  // A list refresh scheduled just before a click must not close the detail.
  clearTimeout(jobListRefreshTimer);
  const request = ++jobDetailRequestSeq;
  activityView = null;
  currentJobId = jobId;
  currentJobSubTab = 'activity';
  apiFetch('/api/jobs/' + jobId).then((job) => {
    if (request !== jobDetailRequestSeq || currentJobId !== jobId) return;
    renderJobDetail(job);
  }).catch((err) => {
    if (request !== jobDetailRequestSeq || currentJobId !== jobId) return;
    addMessage('system', 'Failed to load job: ' + err.message);
    closeJobDetail();
  });
}

function closeJobDetail() {
  loadJobs();
}

function renderJobDetail(job) {
  activityView = null;
  const container = document.querySelector('.jobs-container');
  const stateClass = job.state.replace(' ', '_');

  container.innerHTML = '';

  // Header
  const header = document.createElement('div');
  header.className = 'job-detail-header';

  let headerHtml = '<button class="btn-back" data-action="close-job-detail">&larr; Back</button>'
    + '<h2>' + escapeHtml(job.title) + '</h2>'
    + '<span class="badge ' + stateClass + '">' + escapeHtml(job.state) + '</span>';

  if ((job.state === 'failed' || job.state === 'interrupted') && job.can_restart === true) {
    headerHtml += '<button class="btn-restart" data-action="restart-job" data-id="' + escapeAttr(job.id) + '">Retry</button>';
  }
  if (job.browse_url) {
    headerHtml += '<a class="btn-browse" href="' + escapeAttr(job.browse_url) + '" target="_blank" rel="noopener noreferrer">Browse Files</a>';
  }

  header.innerHTML = headerHtml;
  container.appendChild(header);

  // Sub-tab bar
  const tabs = document.createElement('div');
  tabs.className = 'job-detail-tabs';
  const subtabs = ['overview', 'activity', 'files'];
  for (const st of subtabs) {
    const btn = document.createElement('button');
    btn.textContent = st.charAt(0).toUpperCase() + st.slice(1);
    btn.className = st === currentJobSubTab ? 'active' : '';
    btn.addEventListener('click', () => {
      currentJobSubTab = st;
      renderJobDetail(job);
    });
    tabs.appendChild(btn);
  }
  container.appendChild(tabs);

  // Content
  const content = document.createElement('div');
  content.className = 'job-detail-content';
  container.appendChild(content);

  switch (currentJobSubTab) {
    case 'overview': renderJobOverview(content, job); break;
    case 'files': renderJobFiles(content, job); break;
    case 'activity': renderJobActivity(content, job); break;
  }
}

function metaItem(label, value) {
  return '<div class="meta-item"><div class="meta-label">' + escapeHtml(label)
    + '</div><div class="meta-value">' + escapeHtml(String(value != null ? value : '-'))
    + '</div></div>';
}

function formatDuration(secs) {
  if (secs == null) return '-';
  if (secs < 60) return secs + 's';
  const m = Math.floor(secs / 60);
  const s = secs % 60;
  if (m < 60) return m + 'm ' + s + 's';
  const h = Math.floor(m / 60);
  return h + 'h ' + (m % 60) + 'm';
}

// WI#318 C4: measured elapsed, an advisory historical duration and the
// remaining time are shown as separate fields. Remaining is `unknown` for an
// open-ended job; it is never invented from a max-iteration or timeout limit.
function renderJobTiming(timing) {
  if (!timing) return '';
  let html = '';
  if (timing.estimated_total_secs != null) {
    html += metaItem('Typical completed run', formatDuration(timing.estimated_total_secs));
  }
  if (timing.remaining_secs != null) {
    html += metaItem('Estimated remaining', formatDuration(timing.remaining_secs));
  } else if (timing.remaining_status === 'unknown') {
    html += metaItem('Remaining', 'unknown');
  }
  return html;
}

function renderJobOverview(container, job) {
  // Metadata grid
  const grid = document.createElement('div');
  grid.className = 'job-meta-grid';
  grid.innerHTML = metaItem('Job ID', job.id)
    + metaItem('State', job.state)
    + metaItem('Created', formatDate(job.created_at))
    + metaItem('Started', formatDate(job.started_at))
    + metaItem('Completed', formatDate(job.completed_at))
    + metaItem('Duration', formatDuration(job.elapsed_secs))
    + renderJobTiming(job.timing)
    + (job.job_mode ? metaItem('Mode', job.job_mode) : '');
  container.appendChild(grid);

  // Description
  if (job.description) {
    const descSection = document.createElement('div');
    descSection.className = 'job-description';
    const descHeader = document.createElement('h3');
    descHeader.textContent = 'Description';
    descSection.appendChild(descHeader);
    const descBody = document.createElement('div');
    descBody.className = 'job-description-body';
    descBody.innerHTML = renderMarkdown(job.description);
    descSection.appendChild(descBody);
    container.appendChild(descSection);
  }

  // State transitions timeline
  if (job.transitions.length > 0) {
    const timelineSection = document.createElement('div');
    timelineSection.className = 'job-timeline-section';
    const tlHeader = document.createElement('h3');
    tlHeader.textContent = 'State Transitions';
    timelineSection.appendChild(tlHeader);

    const timeline = document.createElement('div');
    timeline.className = 'timeline';
    for (const t of job.transitions) {
      const entry = document.createElement('div');
      entry.className = 'timeline-entry';
      const dot = document.createElement('div');
      dot.className = 'timeline-dot';
      entry.appendChild(dot);
      const info = document.createElement('div');
      info.className = 'timeline-info';
      info.innerHTML = '<span class="badge ' + t.from.replace(' ', '_') + '">' + escapeHtml(t.from) + '</span>'
        + ' &rarr; '
        + '<span class="badge ' + t.to.replace(' ', '_') + '">' + escapeHtml(t.to) + '</span>'
        + '<span class="timeline-time">' + formatDate(t.timestamp) + '</span>'
        + (t.reason ? '<div class="timeline-reason">' + escapeHtml(t.reason) + '</div>' : '');
      entry.appendChild(info);
      timeline.appendChild(entry);
    }
    timelineSection.appendChild(timeline);
    container.appendChild(timelineSection);
  }
}

function renderJobFiles(container, job) {
  container.innerHTML = '<div class="job-files">'
    + '<div class="job-files-sidebar"><div class="job-files-tree"></div></div>'
    + '<div class="job-files-viewer"><div class="empty-state">Select a file to view</div></div>'
    + '</div>';

  container._jobId = job ? job.id : null;

  apiFetch('/api/jobs/' + job.id + '/files/list?path=').then((data) => {
    jobFilesTreeState = data.entries.map((e) => ({
      name: e.name,
      path: e.path,
      is_dir: e.is_dir,
      children: e.is_dir ? null : undefined,
      expanded: false,
      loaded: false,
    }));
    renderJobFilesTree();
  }).catch(() => {
    const treeContainer = document.querySelector('.job-files-tree');
    if (treeContainer) {
      treeContainer.innerHTML = '<div class="tree-item" style="color:var(--text-secondary)">No project files</div>';
    }
  });
}

function renderJobFilesTree() {
  const treeContainer = document.querySelector('.job-files-tree');
  if (!treeContainer) return;
  treeContainer.innerHTML = '';
  if (!jobFilesTreeState || jobFilesTreeState.length === 0) {
    treeContainer.innerHTML = '<div class="tree-item" style="color:var(--text-secondary)">No files in workspace</div>';
    return;
  }
  renderJobFileNodes(jobFilesTreeState, treeContainer, 0);
}

function renderJobFileNodes(nodes, container, depth) {
  for (const node of nodes) {
    const row = document.createElement('div');
    row.className = 'tree-row';
    row.style.paddingLeft = (depth * 16 + 8) + 'px';

    if (node.is_dir) {
      const arrow = document.createElement('span');
      arrow.className = 'expand-arrow' + (node.expanded ? ' expanded' : '');
      arrow.textContent = '\u25B6';
      arrow.addEventListener('click', (e) => {
        e.stopPropagation();
        toggleJobFileExpand(node);
      });
      row.appendChild(arrow);

      const label = document.createElement('span');
      label.className = 'tree-label dir';
      label.textContent = node.name;
      label.addEventListener('click', () => toggleJobFileExpand(node));
      row.appendChild(label);
    } else {
      const spacer = document.createElement('span');
      spacer.className = 'expand-arrow-spacer';
      row.appendChild(spacer);

      const label = document.createElement('span');
      label.className = 'tree-label file';
      label.textContent = node.name;
      label.addEventListener('click', () => readJobFile(node.path));
      row.appendChild(label);
    }

    container.appendChild(row);

    if (node.is_dir && node.expanded && node.children) {
      const childContainer = document.createElement('div');
      childContainer.className = 'tree-children';
      renderJobFileNodes(node.children, childContainer, depth + 1);
      container.appendChild(childContainer);
    }
  }
}

function getJobId() {
  const container = document.querySelector('.job-detail-content');
  return (container && container._jobId) || null;
}

function toggleJobFileExpand(node) {
  if (node.expanded) {
    node.expanded = false;
    renderJobFilesTree();
    return;
  }
  if (node.loaded) {
    node.expanded = true;
    renderJobFilesTree();
    return;
  }
  const jobId = getJobId();
  apiFetch('/api/jobs/' + jobId + '/files/list?path=' + encodeURIComponent(node.path)).then((data) => {
    node.children = data.entries.map((e) => ({
      name: e.name,
      path: e.path,
      is_dir: e.is_dir,
      children: e.is_dir ? null : undefined,
      expanded: false,
      loaded: false,
    }));
    node.loaded = true;
    node.expanded = true;
    renderJobFilesTree();
  }).catch(() => {});
}

function readJobFile(path) {
  const viewer = document.querySelector('.job-files-viewer');
  if (!viewer) return;
  const jobId = getJobId();
  apiFetch('/api/jobs/' + jobId + '/files/read?path=' + encodeURIComponent(path)).then((data) => {
    viewer.innerHTML = '<div class="job-files-path">' + escapeHtml(path) + '</div>'
      + '<pre class="job-files-content">' + escapeHtml(data.content) + '</pre>';
  }).catch((err) => {
    viewer.innerHTML = '<div class="empty-state">Error: ' + escapeHtml(err.message) + '</div>';
  });
}

// --- Activity tab (unified for all sandbox jobs) ---

let activityCurrentJobId = null;
// The view currently on screen. It is replaced wholesale on every render, so a
// late history reply or a live tick belonging to a view that has since been
// replaced (another job, another tab, a re-render) is recognised and dropped
// instead of writing into the visible view.
let activityView = null;
let activityViewSeq = 0;

// Authentication can change without reloading the page. Expire the visible
// view, outstanding history callbacks and retained events together.
function clearJobActivity() {
  currentJobId = null;
  activityView = null;
  activityCurrentJobId = null;
  jobEvents.clear();
  for (const timer of jobEventsCleanupTimers.values()) clearTimeout(timer);
  jobEventsCleanupTimers.clear();
  const terminal = document.getElementById('activity-terminal');
  if (terminal) terminal.textContent = '';
}

// State of one rendered Activity view (WI#1217).
//   rendered - highest live sequence already rendered into this view. A
//              sequence, not an array index, so evicting from the capped buffer
//              or swapping in a fresh buffer after cleanup cannot make the view
//              skip or repeat a row.
//   prompt  - identity of the newest prompt submission made from this view
//              (WI#1222). A response only acts on the view and the submission
//              that produced it.
function newActivityView(jobId) {
  activityViewSeq += 1;
  return {
    token: activityViewSeq, jobId: jobId, rendered: 0, prompt: null,
    historyCursor: null, loadingOlder: false, firstStored: null, leadingLegacyCount: 0,
  };
}

function isActivityViewCurrent(view) {
  return activityView !== null && activityView.token === view.token;
}

// The daemon assigns sortable IDs before storage and broadcast diverge. Keep
// them on the visible rows: expiry/eviction cannot erase a match, and there
// is no second unbounded buffer. Find the first stamped row >= id, skipping
// legacy rows and local notices (e.g. a failed prompt).
function activityInsertionPoint(terminal, id) {
  const rows = terminal.children;
  let lo = 0;
  let hi = rows.length;
  const last = hi && rows[hi - 1].getAttribute('data-activity-id');
  if (last && last < id) return null;
  while (lo < hi) {
    const mid = Math.floor((lo + hi) / 2);
    let i = mid;
    while (i >= lo && !rows[i].getAttribute('data-activity-id')) i--;
    if (i < lo || rows[i].getAttribute('data-activity-id') < id) lo = mid + 1;
    else hi = i;
  }
  return rows[lo] || null;
}

function insertActivityRow(terminal, id, type, data, stored) {
  const before = id ? activityInsertionPoint(terminal, id) : null;
  const duplicate = before && before.getAttribute('data-activity-id') === id;
  // History can supply an explicit outcome or a structured supervisor event
  // whose live projection was a status. Keep the richer version either way.
  if (duplicate && !stored) return false;
  if (duplicate && type === before.getAttribute('data-event-type')
      && type !== 'tool_result' && type !== 'result') return false;
  const target = before ? document.createDocumentFragment() : terminal;
  const row = appendActivityEvent(target, type, data);
  if (id) row.setAttribute('data-activity-id', id);
  if (duplicate) {
    if (before.innerHTML === row.innerHTML) return false;
    if (before.querySelector('details[open]')) row.querySelector('details')?.setAttribute('open', '');
    terminal.replaceChild(row, before);
  } else if (before) {
    terminal.insertBefore(target, before);
  }
  return true;
}

function scrollActivityToEnd(terminal) {
  const autoScroll = document.getElementById('activity-autoscroll');
  if (!autoScroll || autoScroll.checked) {
    terminal.scrollTop = terminal.scrollHeight;
  }
}

// Consume live events in arrival order; each row takes its place by ID.
function appendNewLiveEvents(terminal, view, follow = true) {
  let changed = false;
  for (const evt of jobEvents.get(view.jobId) || []) {
    if (evt.seq <= view.rendered) continue;
    if (insertActivityRow(terminal, evt.data.event_id, evt.type.slice(4), evt.data, false)) {
      changed = true;
    }
    view.rendered = evt.seq;
  }
  if (changed && follow) scrollActivityToEnd(terminal);
}

// Database order determines each legacy run's neighbors, not the order of
// the stamped stream. Prefer the preceding stamp when the two orders disagree.
// Until that stamp loads, park the leading run before its saved successor.
function placeLegacyActivityRows(terminal, view, events) {
  if (!events.length) return;
  let i = 0;
  function readRun() {
    const fragment = document.createDocumentFragment();
    while (i < events.length && !events[i].event_id) {
      const event = events[i++];
      appendActivityEvent(fragment, event.event_type, event.data);
    }
    return fragment;
  }

  const leading = readRun();
  const leadingCount = i;
  if (i === events.length) {
    // A legacy-only page extends the unresolved run across another seam.
    const first = leading.firstChild;
    terminal.insertBefore(leading, view.firstStored || terminal.firstChild);
    view.firstStored = first;
    view.leadingLegacyCount += leadingCount;
    return;
  }
  const firstStamp = activityInsertionPoint(terminal, events[i].event_id);
  while (i < events.length) {
    const id = events[i++].event_id;
    if (i < events.length && events[i].event_id) continue;
    const run = readRun();
    if (i === events.length) {
      // The previous page's leading run now has a known predecessor. Move
      // the nodes, preserving expanded details and any captured scroll anchor.
      let row = view.firstStored;
      for (let n = 0; n < view.leadingLegacyCount; n++) {
        const next = row.nextSibling;
        run.appendChild(row);
        row = next;
      }
    }
    if (run.firstChild) terminal.insertBefore(run, activityInsertionPoint(terminal, id).nextSibling);
  }
  view.firstStored = leading.firstChild || firstStamp;
  view.leadingLegacyCount = leadingCount;
  if (leading.firstChild) terminal.insertBefore(leading, firstStamp);
}

function settleActivityHistory(terminal, view, events, olderPage) {
  for (const row of events) {
    if (row.event_id) {
      insertActivityRow(terminal, row.event_id, row.event_type, row.data, true);
    }
  }
  placeLegacyActivityRows(terminal, view, events);
  appendNewLiveEvents(terminal, view, false);
  if (!olderPage) scrollActivityToEnd(terminal);
}

// The history endpoint serves one bounded page per request (WI#1223). A
// terminal result can be persisted before rows that display earlier, so a
// cutoff must never be silent: the cursor is the smallest database row id the
// previous page returned, and the view offers to load the page behind it.
function activityHistoryUrl(jobId, before) {
  const path = '/api/jobs/' + jobId + '/events';
  return before == null ? path : path + '?before=' + encodeURIComponent(before);
}

function updateActivityOlderControl(view, hasMore, nextBefore) {
  const control = document.getElementById('activity-older-bar');
  if (!control) return;
  view.historyCursor = hasMore ? nextBefore : null;
  control.hidden = !hasMore;
}

// Keep the reading position when older rows arrive: the user asked for
// history, not for the viewport to move under them. Older rows are not all
// prepended — stamped rows take their place by event_id — so part of an older
// page can land below the reader, where total height growth overstates the
// shift. Anchor on the first visible row and correct by its own offset change.
function activityRowOffset(terminal, row) {
  return row.getBoundingClientRect().top - terminal.getBoundingClientRect().top;
}

function findActivityRow(terminal, id) {
  for (const row of terminal.children) {
    if (row.getAttribute('data-activity-id') === id) return row;
  }
  return null;
}

function captureActivityAnchor(terminal) {
  const edge = terminal.getBoundingClientRect().top;
  const top = edge + terminal.clientTop;
  const bottom = top + terminal.clientHeight;
  for (const row of terminal.children) {
    if (row.style.display === 'none') continue;
    const box = row.getBoundingClientRect();
    if (Math.min(box.bottom, bottom) > Math.max(box.top, top)) {
      return { row: row, id: row.getAttribute('data-activity-id'), offset: box.top - edge };
    }
  }
  return null;
}

function restoreActivityAnchor(terminal, anchor) {
  if (!anchor) return;
  // A richer stored row can replace the captured node; reacquire it by its
  // event_id rather than by the detached element.
  let row = anchor.row;
  if (!terminal.contains(row)) row = anchor.id ? findActivityRow(terminal, anchor.id) : null;
  if (!row || !terminal.contains(row) || row.style.display === 'none') return;
  terminal.scrollTop += activityRowOffset(terminal, row) - anchor.offset;
}

function loadOlderActivityHistory(view, terminal) {
  const before = view.historyCursor;
  if (before == null || view.loadingOlder) return;
  view.loadingOlder = true;
  const button = document.getElementById('activity-older-btn');
  if (button) button.disabled = true;
  apiFetch(activityHistoryUrl(view.jobId, before)).then((data) => {
    if (!isActivityViewCurrent(view)) return;
    if (data && data.job_id && data.job_id !== view.jobId) return;
    const events = (data && Array.isArray(data.events)) ? data.events : [];
    const anchor = captureActivityAnchor(terminal);
    settleActivityHistory(terminal, view, events, true);
    restoreActivityAnchor(terminal, anchor);
    updateActivityOlderControl(view, !!(data && data.has_more), data ? data.next_before : null);
  }).catch(() => {
    if (isActivityViewCurrent(view)) refreshActivityTab(view.jobId);
  }).finally(() => {
    view.loadingOlder = false;
    if (button) button.disabled = false;
  });
}

function renderJobActivity(container, job) {
  activityCurrentJobId = job ? job.id : null;
  const view = newActivityView(activityCurrentJobId);
  activityView = view;

  let html = '<div class="activity-toolbar">'
    + '<select id="activity-type-filter">'
    + '<option value="all">All Events</option>'
    + '<option value="message">Messages</option>'
    + '<option value="tool_use">Tool Calls</option>'
    + '<option value="tool_result">Results</option>'
    + '</select>'
    + '<label class="logs-checkbox"><input type="checkbox" id="activity-autoscroll" checked> Auto-scroll</label>'
    + '</div>'
    + '<div class="activity-older-bar" id="activity-older-bar" hidden>'
    + '<button id="activity-older-btn" title="Load older events from this job\'s history">Load older events</button>'
    + '</div>'
    + '<div class="activity-terminal" id="activity-terminal"></div>';

  if (job && job.can_prompt === true) {
    html += '<div class="activity-input-bar" id="activity-input-bar">'
      + '<input type="text" id="activity-prompt-input" placeholder="Send follow-up prompt..." />'
      + '<button id="activity-send-btn">Send</button>'
      + '<button id="activity-done-btn" title="Signal done">Done</button>'
      + '</div>'
      // A rejection has to survive the Activity filter and a later re-render,
      // so it lives beside the input rather than inside the terminal.
      + '<div class="activity-prompt-error" id="activity-prompt-error" role="alert" hidden></div>';
  }

  container.innerHTML = html;

  document.getElementById('activity-type-filter').addEventListener('change', applyActivityFilter);

  const terminal = document.getElementById('activity-terminal');
  const input = document.getElementById('activity-prompt-input');
  const bar = document.getElementById('activity-input-bar');
  const sendBtn = document.getElementById('activity-send-btn');
  const doneBtn = document.getElementById('activity-done-btn');
  const olderBtn = document.getElementById('activity-older-btn');
  // One submission handler for all three controls; the handler closes over the
  // nodes it rendered, so a later view can never be reached through a global ID.
  const submit = (done) => () => sendJobPrompt(view, { input: input, bar: bar, terminal: terminal }, done);

  if (sendBtn) sendBtn.addEventListener('click', submit(false));
  if (doneBtn) doneBtn.addEventListener('click', submit(true));
  if (olderBtn) olderBtn.addEventListener('click', () => loadOlderActivityHistory(view, terminal));
  if (input) input.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') submit(false)();
  });

  if (!job || !job.id) return;

  // Render the retained window now: a result timer or the very next arrival
  // can remove the first buffered row while the history request is pending.
  appendNewLiveEvents(terminal, view);
  // Either callback may run long after the view was replaced; a detached view
  // must never move the visible job's progress.
  apiFetch(activityHistoryUrl(job.id, null)).then((data) => {
    if (!isActivityViewCurrent(view)) return;
    if (data && data.job_id && data.job_id !== view.jobId) return;
    const events = (data && Array.isArray(data.events)) ? data.events : [];
    settleActivityHistory(terminal, view, events, false);
    updateActivityOlderControl(view, !!(data && data.has_more), data ? data.next_before : null);
  }).catch(() => {
    if (!isActivityViewCurrent(view)) return;
    appendNewLiveEvents(terminal, view);
  });
}

function applyActivityFilter() {
  const filter = document.getElementById('activity-type-filter').value;
  const events = document.querySelectorAll('#activity-terminal .activity-event');
  for (const el of events) {
    if (filter === 'all') {
      el.style.display = '';
    } else {
      el.style.display = el.getAttribute('data-event-type') === filter ? '' : 'none';
    }
  }
}

// --- Activity outcome (WI#1214) ---
//
// A tool result or terminal job result is shown as success, failure or unknown.
// An explicit `success` boolean always wins. Producers that only name a terminal
// `status` (ACP stop reasons, external workers) are read through the two
// allowlists. An absent or unrecognised outcome stays unknown: the failure text
// is a safe preview, not a contract, so the outcome is never inferred from it.

const ACTIVITY_SUCCESS_STATUSES = ['completed', 'complete', 'success', 'succeeded', 'done'];
const ACTIVITY_FAILURE_STATUSES = [
  'error', 'failed', 'failure', 'stuck', 'cancelled', 'canceled',
  'timed_out', 'timeout', 'refused',
];

function activityOutcome(data) {
  if (!data || typeof data !== 'object') return 'unknown';
  if (typeof data.success === 'boolean') return data.success ? 'success' : 'failure';
  const status = typeof data.status === 'string' ? data.status.toLowerCase() : null;
  if (status === null) return 'unknown';
  if (ACTIVITY_SUCCESS_STATUSES.indexOf(status) !== -1) return 'success';
  if (ACTIVITY_FAILURE_STATUSES.indexOf(status) !== -1) return 'failure';
  return 'unknown';
}

function activityOutcomeIcon(outcome) {
  if (outcome === 'success') return '&#10003;';
  if (outcome === 'failure') return '&#10007;';
  return '&#8211;';
}

function appendActivityEvent(terminal, eventType, data) {
  if (!terminal) return;
  // An empty worker payload must not interrupt replay of later events.
  if (data == null) data = {};
  const el = document.createElement('div');
  el.className = 'activity-event activity-event-' + eventType;
  el.setAttribute('data-event-type', eventType);

  // Respect current filter
  const filterEl = document.getElementById('activity-type-filter');
  if (filterEl && filterEl.value !== 'all' && filterEl.value !== eventType) {
    el.style.display = 'none';
  }

  switch (eventType) {
    case 'message':
      el.innerHTML = '<span class="activity-role">' + escapeHtml(data.role || 'assistant') + '</span> '
        + '<span class="activity-content">' + escapeHtml(data.content || '') + '</span>';
      break;
    case 'tool_use':
      el.innerHTML = '<details class="activity-tool-block"><summary>'
        + '<span class="activity-tool-icon">&#9881;</span> '
        + escapeHtml(data.tool_name || 'tool')
        + '</summary><pre class="activity-tool-input">'
        + escapeHtml(typeof data.input === 'string' ? data.input : JSON.stringify(data.input, null, 2))
        + '</pre></details>';
      break;
    case 'tool_result': {
      const trOutcome = activityOutcome(data);
      const trIcon = activityOutcomeIcon(trOutcome);
      const trOutput = data.output || data.error || '';
      const trClass = 'activity-tool-block activity-tool-result'
        + (trOutcome === 'failure' ? ' activity-tool-error' : '')
        + (trOutcome === 'unknown' ? ' activity-tool-unknown' : '');
      el.innerHTML = '<details class="' + trClass + '"><summary>'
        + '<span class="activity-tool-icon" data-outcome="' + trOutcome + '">' + trIcon + '</span> '
        + escapeHtml(data.tool_name || 'result')
        + '</summary><pre class="activity-tool-output">'
        + escapeHtml(trOutput)
        + '</pre></details>';
      break;
    }
    case 'status':
      el.innerHTML = '<span class="activity-status">' + escapeHtml(data.message || '') + '</span>';
      break;
    case 'result': {
      el.className += ' activity-final';
      const outcome = activityOutcome(data);
      el.innerHTML = '<span class="activity-result-status" data-outcome="' + outcome + '">'
        + escapeHtml(data.message || data.error || data.content || data.status || outcome) + '</span>';
      if (data.session_id) {
        el.innerHTML += ' <span class="activity-session-id">session: ' + escapeHtml(data.session_id) + '</span>';
      }
      break;
    }
    default:
      el.innerHTML = '<span class="activity-status">' + escapeHtml(JSON.stringify(data)) + '</span>';
  }

  terminal.appendChild(el);
  return el;
}

function refreshActivityTab(jobId) {
  if (activityCurrentJobId !== jobId) return;
  if (currentJobSubTab !== 'activity') return;
  const view = activityView;
  if (!view || view.jobId !== jobId) return;
  if (!isActivityViewCurrent(view)) return;
  const terminal = document.getElementById('activity-terminal');
  if (!terminal) return;
  // Keep rendering ticks during a slow request (the live buffer is capped),
  // but pin the reader rather than following the tail until the page settles.
  const anchor = view.loadingOlder ? captureActivityAnchor(terminal) : null;
  appendNewLiveEvents(terminal, view, !view.loadingOlder);
  if (anchor) restoreActivityAnchor(terminal, anchor);
}

// A rejection stays readable beside the input, whatever the Activity filter is
// set to. The terminal row is a local notice: it is not in /api/jobs/{id}/events
// and the next re-render would drop it.
function showActivityPromptError(view, nodes, message) {
  if (!isActivityViewCurrent(view) || view.prompt !== nodes.submission) return;
  const notice = document.getElementById('activity-prompt-error');
  if (notice && notice.isConnected) {
    notice.textContent = message;
    notice.hidden = false;
  }
  if (nodes.terminal && nodes.terminal.isConnected) {
    appendActivityEvent(nodes.terminal, 'status', { message: message });
  }
}

// WI#1222: a prompt response may only touch the view and the submission that
// produced it. Every node is captured when the control is activated, and each
// callback re-checks both identities before it writes:
//   - the view token rejects a response that arrives after another job, tab or
//     re-render replaced the Activity view — including reopening the same job;
//   - the submission rejects a response from a superseded request;
//   - the draft is cleared only when it has not been edited since the submit,
//     so a newer unsent draft survives, even one that retypes the same text.
function sendJobPrompt(view, nodes, done) {
  if (!view || !isActivityViewCurrent(view)) return;
  const input = nodes.input;
  const content = input ? input.value.trim() : '';
  if (!content && !done) return;

  const submission = { edits: 0, cleared: false };
  view.prompt = submission;
  nodes.submission = submission;
  // A new submission retires the previous notice; the input is never touched.
  const notice = document.getElementById('activity-prompt-error');
  if (notice) {
    notice.textContent = '';
    notice.hidden = true;
  }
  if (input) input.addEventListener('input', () => { submission.edits += 1; });

  apiFetch('/api/jobs/' + view.jobId + '/prompt', {
    method: 'POST',
    body: { content: content || '(done)', done: done },
  }).then(() => {
    if (!isActivityViewCurrent(view) || view.prompt !== submission) return;
    if (input && input.isConnected && submission.edits === 0) {
      input.value = '';
      submission.cleared = true;
    }
    if (done && nodes.bar && nodes.bar.isConnected) {
      nodes.bar.innerHTML = '<span class="activity-status">Done signal sent</span>';
    }
  }).catch((err) => {
    showActivityPromptError(view, nodes, 'Failed to send: ' + err.message);
  });
}

// --- Routines ---

let currentRoutineId = null;

function loadRoutines() {
  currentRoutineId = null;

  // Restore list view if detail was open
  const detail = document.getElementById('routine-detail');
  if (detail) detail.style.display = 'none';
  const table = document.getElementById('routines-table');
  if (table) table.style.display = '';

  Promise.all([
    apiFetch('/api/routines/summary'),
    apiFetch('/api/routines'),
  ]).then(([summary, listData]) => {
    renderRoutinesSummary(summary);
    renderRoutinesList(listData.routines);
  }).catch(() => {});
}

function renderRoutinesSummary(s) {
  document.getElementById('routines-summary').innerHTML = ''
    + summaryCard(I18n.t('routines.summary.total'), s.total, '')
    + summaryCard(I18n.t('routines.summary.enabled'), s.enabled, 'active')
    + summaryCard(I18n.t('routines.summary.disabled'), s.disabled, '')
    + summaryCard(I18n.t('routines.summary.failing'), s.failing, 'failed')
    + summaryCard(I18n.t('routines.summary.runsToday'), s.runs_today, 'completed');
}

function renderRoutinesList(routines) {
  const tbody = document.getElementById('routines-tbody');
  const empty = document.getElementById('routines-empty');

  if (!routines || routines.length === 0) {
    tbody.innerHTML = '';
    empty.style.display = 'block';
    return;
  }

  empty.style.display = 'none';
  tbody.innerHTML = routines.map((r) => {
    const statusClass = r.status === 'active' ? 'completed'
      : r.status === 'failing' ? 'failed'
      : 'pending';

    const toggleLabel = r.enabled ? 'Disable' : 'Enable';
    const toggleClass = r.enabled ? 'btn-cancel' : 'btn-restart';
    const triggerTitle = (r.trigger_type === 'cron' && r.trigger_raw)
      ? ' title="' + escapeAttr(r.trigger_raw) + '"'
      : '';

    return '<tr class="routine-row" data-action="open-routine" data-id="' + escapeAttr(r.id) + '">'
      + '<td>' + escapeHtml(r.name) + '</td>'
      + '<td' + triggerTitle + '>' + escapeHtml(r.trigger_summary) + '</td>'
      + '<td>' + escapeHtml(r.action_type) + '</td>'
      + '<td>' + formatRelativeTime(r.last_run_at) + '</td>'
      + '<td>' + formatRelativeTime(r.next_fire_at) + '</td>'
      + '<td>' + r.run_count + '</td>'
      + '<td><span class="badge ' + statusClass + '">' + escapeHtml(r.status) + '</span></td>'
      + '<td>'
      + '<button class="' + toggleClass + '" data-action="toggle-routine" data-id="' + escapeAttr(r.id) + '">' + toggleLabel + '</button> '
      + '<button class="btn-restart" data-action="trigger-routine" data-id="' + escapeAttr(r.id) + '">Run</button> '
      + '<button class="btn-cancel" data-action="delete-routine" data-id="' + escapeAttr(r.id) + '" data-name="' + escapeAttr(r.name) + '">Delete</button>'
      + '</td>'
      + '</tr>';
  }).join('');
}

function openRoutineDetail(id) {
  currentRoutineId = id;
  apiFetch('/api/routines/' + id).then((routine) => {
    renderRoutineDetail(routine);
  }).catch((err) => {
    showToast('Failed to load routine: ' + err.message, 'error');
  });
}

function closeRoutineDetail() {
  currentRoutineId = null;
  loadRoutines();
}

function renderRoutineDetail(routine) {
  const table = document.getElementById('routines-table');
  if (table) table.style.display = 'none';
  document.getElementById('routines-empty').style.display = 'none';

  const detail = document.getElementById('routine-detail');
  detail.style.display = 'block';

  const statusClass = !routine.enabled ? 'pending'
    : routine.consecutive_failures > 0 ? 'failed'
    : 'completed';
  const statusLabel = !routine.enabled ? 'disabled'
    : routine.consecutive_failures > 0 ? 'failing'
    : 'active';

  let html = '<div class="job-detail-header">'
    + '<button class="btn-back" data-action="close-routine-detail">&larr; Back</button>'
    + '<h2>' + escapeHtml(routine.name) + '</h2>'
    + '<span class="badge ' + statusClass + '">' + escapeHtml(statusLabel) + '</span>'
    + '</div>';

  // Metadata grid
  html += '<div class="job-meta-grid">'
    + metaItem('Routine ID', routine.id)
    + metaItem('Enabled', routine.enabled ? 'Yes' : 'No')
    + metaItem('Run Count', routine.run_count)
    + metaItem('Failures', routine.consecutive_failures)
    + metaItem('Last Run', formatDate(routine.last_run_at))
    + metaItem('Next Fire', formatDate(routine.next_fire_at))
    + metaItem('Created', formatDate(routine.created_at))
    + '</div>';

  // Description
  if (routine.description) {
    html += '<div class="job-description"><h3>Description</h3>'
      + '<div class="job-description-body">' + escapeHtml(routine.description) + '</div></div>';
  }

  // Trigger config
  if (routine.trigger_type === 'cron') {
    const summary = routine.trigger_summary || 'cron';
    const raw = routine.trigger_raw || '';
    const timezone = routine.trigger && routine.trigger.timezone ? String(routine.trigger.timezone) : '';
    html += '<div class="job-description"><h3>Trigger</h3>'
      + '<div class="job-description-body"><strong>' + escapeHtml(summary) + '</strong></div>';
    if (raw) {
      html += '<div class="job-meta-item">'
        + '<span class="job-meta-label">Raw</span>'
        + '<span class="job-meta-value">' + escapeHtml(raw + (timezone ? ' (' + timezone + ')' : '')) + '</span>'
        + '</div>';
    }
    html += '</div>';
  } else {
    html += '<div class="job-description"><h3>Trigger</h3>'
      + '<pre class="action-json">' + escapeHtml(JSON.stringify(routine.trigger, null, 2)) + '</pre></div>';
  }

  html += '<div class="job-description"><h3>Action</h3>'
    + '<pre class="action-json">' + escapeHtml(JSON.stringify(routine.action, null, 2)) + '</pre></div>';

  // Recent runs
  if (routine.recent_runs && routine.recent_runs.length > 0) {
    html += '<div class="job-timeline-section"><h3>Recent Runs</h3>'
      + '<table class="routines-table"><thead><tr>'
      + '<th>Trigger</th><th>Started</th><th>Completed</th><th>Status</th><th>Summary</th><th>Tokens</th>'
      + '</tr></thead><tbody>';
    for (const run of routine.recent_runs) {
      const runStatusClass = run.status === 'ok' ? 'completed'
        : run.status === 'failed' ? 'failed'
        : run.status === 'attention' ? 'stuck'
        : 'in_progress';
      html += '<tr>'
        + '<td>' + escapeHtml(run.trigger_type) + '</td>'
        + '<td>' + formatDate(run.started_at) + '</td>'
        + '<td>' + formatDate(run.completed_at) + '</td>'
        + '<td><span class="badge ' + runStatusClass + '">' + escapeHtml(run.status) + '</span></td>'
        + '<td>' + escapeHtml(run.result_summary || '-')
          + (run.job_id ? ' <a href="#" data-action="view-run-job" data-id="' + escapeAttr(run.job_id) + '">[view job]</a>' : '')
          + '</td>'
        + '<td>' + (run.tokens_used != null ? run.tokens_used : '-') + '</td>'
        + '</tr>';
    }
    html += '</tbody></table></div>';
  }

  detail.innerHTML = html;
}

function triggerRoutine(id) {
  apiFetch('/api/routines/' + id + '/trigger', { method: 'POST' })
    .then(() => {
      showToast('Routine triggered', 'success');
      if (currentRoutineId === id) openRoutineDetail(id);
      else loadRoutines();
    })
    .catch((err) => showToast('Trigger failed: ' + err.message, 'error'));
}

function toggleRoutine(id) {
  apiFetch('/api/routines/' + id + '/toggle', { method: 'POST' })
    .then((res) => {
      showToast('Routine ' + (res.status || 'toggled'), 'success');
      if (currentRoutineId) openRoutineDetail(currentRoutineId);
      else loadRoutines();
    })
    .catch((err) => showToast('Toggle failed: ' + err.message, 'error'));
}

function deleteRoutine(id, name) {
  showConfirmModal(I18n.t('routines.confirmDelete', { name: name }), '', function() {
    apiFetch('/api/routines/' + id, { method: 'DELETE' })
      .then(() => {
        showToast(I18n.t('routines.deleted'), 'success');
        if (currentRoutineId === id) closeRoutineDetail();
        else loadRoutines();
      })
      .catch((err) => showToast(I18n.t('routines.deleteFailed', { message: err.message }), 'error'));
  }, I18n.t('btn.confirm'), 'btn-danger');
}

function formatRelativeTime(isoString) {
  if (!isoString) return '-';
  const d = new Date(isoString);
  const now = Date.now();
  const diffMs = now - d.getTime();
  const absDiff = Math.abs(diffMs);
  const future = diffMs < 0;

  if (absDiff < 60000)
    return future ? I18n.t('time.lessThan1MinuteFromNow') : I18n.t('time.lessThan1MinuteAgo');
  if (absDiff < 3600000) {
    const m = Math.floor(absDiff / 60000);
    return future ? I18n.t('time.minutesFromNow', { n: m }) : I18n.t('time.minutesAgo', { n: m });
  }
  if (absDiff < 86400000) {
    const h = Math.floor(absDiff / 3600000);
    return future ? I18n.t('time.hoursFromNow', { n: h }) : I18n.t('time.hoursAgo', { n: h });
  }
  const days = Math.floor(absDiff / 86400000);
  return future ? I18n.t('time.daysFromNow', { n: days }) : I18n.t('time.daysAgo', { n: days });
}

// --- Missions (read-only observability, work item #217) ---

let currentMissionId = null;

function loadMissions() {
  currentMissionId = null;

  const detail = document.getElementById('mission-detail');
  if (detail) detail.style.display = 'none';
  const table = document.getElementById('missions-table');
  if (table) table.style.display = '';

  Promise.all([
    apiFetch('/api/missions/summary'),
    apiFetch('/api/missions'),
  ]).then(([summary, listData]) => {
    renderMissionsSummary(summary);
    renderMissionsList(listData.missions);
  }).catch(() => {});
}

function renderMissionsSummary(s) {
  document.getElementById('missions-summary').innerHTML = ''
    + summaryCard(I18n.t('missions.summary.total'), s.total, '')
    + summaryCard(I18n.t('missions.summary.active'), s.active, 'active')
    + summaryCard(I18n.t('missions.summary.paused'), s.paused, '')
    + summaryCard(I18n.t('missions.summary.budgetExhausted'), s.budget_exhausted, 'failed')
    + summaryCard(I18n.t('missions.summary.neverFired'), s.never_fired, 'pending');
}

function missionStatusBadge(m) {
  const status = (m.status || '').toLowerCase();
  if (status === 'active' && m.budget_exhausted) {
    return '<span class="badge failed">' + escapeHtml(I18n.t('missions.statusBudgetExhausted')) + '</span>';
  }
  const cls = status === 'active' ? 'completed'
    : status === 'paused' ? 'pending'
    : status === 'completed' ? 'completed'
    : 'stuck';
  return '<span class="badge ' + cls + '">' + escapeHtml(m.status) + '</span>';
}

function renderMissionsList(missions) {
  const tbody = document.getElementById('missions-tbody');
  const empty = document.getElementById('missions-empty');

  if (!missions || missions.length === 0) {
    tbody.innerHTML = '';
    empty.style.display = 'block';
    return;
  }

  empty.style.display = 'none';
  tbody.innerHTML = missions.map((m) => {
    const today = (m.max_threads_per_day > 0
      ? m.threads_today + ' / ' + m.max_threads_per_day
      : String(m.threads_today)) + (m.threads_today_date ? ' (' + m.threads_today_date + ')' : '');
    return '<tr class="routine-row" data-action="open-mission" data-id="' + escapeAttr(m.id) + '">'
      + '<td>' + escapeHtml(m.name) + '</td>'
      + '<td>' + escapeHtml(m.cadence_type) + '</td>'
      + '<td>' + m.thread_count + '</td>'
      + '<td>' + escapeHtml(today) + '</td>'
      + '<td>' + formatRelativeTime(m.last_fired_at) + '</td>'
      + '<td>' + missionStatusBadge(m) + '</td>'
      + '</tr>';
  }).join('');
}

function openMissionDetail(id) {
  currentMissionId = id;
  apiFetch('/api/missions/' + id).then((res) => {
    renderMissionDetail(res.mission);
  }).catch((err) => {
    showToast('Failed to load mission: ' + err.message, 'error');
  });
}

function closeMissionDetail() {
  currentMissionId = null;
  loadMissions();
}

function renderMissionDetail(mission) {
  const table = document.getElementById('missions-table');
  if (table) table.style.display = 'none';
  document.getElementById('missions-empty').style.display = 'none';

  const detail = document.getElementById('mission-detail');
  detail.style.display = 'block';

  const status = (mission.status || '').toLowerCase();
  const statusClass = status === 'active' && mission.budget_exhausted ? 'failed'
    : status === 'active' ? 'completed'
    : status === 'paused' ? 'pending'
    : 'stuck';
  const statusLabel = status === 'active' && mission.budget_exhausted
    ? I18n.t('missions.statusBudgetExhausted')
    : mission.status;

  let html = '<div class="job-detail-header">'
    + '<button class="btn-back" data-action="close-mission-detail">&larr; Back</button>'
    + '<h2>' + escapeHtml(mission.name) + '</h2>'
    + '<span class="badge ' + statusClass + '">' + escapeHtml(statusLabel) + '</span>'
    + '</div>';

  html += '<div class="job-meta-grid">'
    + metaItem('Mission ID', mission.id)
    + metaItem(I18n.t('missions.cadence'), mission.cadence_type)
    + metaItem(I18n.t('missions.threads'), mission.thread_count)
    + metaItem(I18n.t('missions.threadsToday'), mission.threads_today + (mission.threads_today_date ? ' (' + mission.threads_today_date + ')' : ''))
    + metaItem(I18n.t('missions.dailyBudget'), mission.max_threads_per_day > 0 ? mission.max_threads_per_day : I18n.t('missions.unlimited'))
    + metaItem(I18n.t('missions.lastFired'), formatDate(mission.last_fired_at))
    + metaItem(I18n.t('missions.nextFire'), formatDate(mission.next_fire_at))
    + metaItem(I18n.t('missions.created'), formatDate(mission.created_at))
    + '</div>';

  if (mission.goal) {
    html += '<div class="job-description"><h3>' + escapeHtml(I18n.t('missions.goal')) + '</h3>'
      + '<div class="job-description-body">' + escapeHtml(mission.goal) + '</div></div>';
  }

  if (mission.current_focus) {
    html += '<div class="job-description"><h3>' + escapeHtml(I18n.t('missions.currentFocus')) + '</h3>'
      + '<div class="job-description-body">' + escapeHtml(mission.current_focus) + '</div></div>';
  }

  if (mission.success_criteria) {
    html += '<div class="job-description"><h3>' + escapeHtml(I18n.t('missions.successCriteria')) + '</h3>'
      + '<div class="job-description-body">' + escapeHtml(mission.success_criteria) + '</div></div>';
  }

  if (mission.cadence) {
    html += '<div class="job-description"><h3>' + escapeHtml(I18n.t('missions.cadence')) + '</h3>'
      + '<pre class="action-json">' + escapeHtml(JSON.stringify(mission.cadence, null, 2)) + '</pre></div>';
  }

  if (mission.approach_history && mission.approach_history.length > 0) {
    html += '<div class="job-description"><h3>' + escapeHtml(I18n.t('missions.approachHistory')) + '</h3>'
      + '<div class="job-description-body">' + mission.approach_history.map(escapeHtml).join('<hr>') + '</div></div>';
  }

  if (mission.threads && mission.threads.length > 0) {
    html += '<div class="job-timeline-section"><h3>' + escapeHtml(I18n.t('missions.spawnedThreads')) + '</h3>'
      + '<table class="routines-table"><thead><tr>'
      + '<th>' + escapeHtml(I18n.t('missions.threadGoal')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('missions.threadType')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('missions.threadState')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('missions.threadSteps')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('missions.threadTokens')) + '</th>'
      + '<th>' + escapeHtml(I18n.t('missions.threadCreated')) + '</th>'
      + '</tr></thead><tbody>';
    for (const t of mission.threads) {
      html += '<tr>'
        + '<td>' + escapeHtml(t.goal || '-') + '</td>'
        + '<td>' + escapeHtml(t.thread_type) + '</td>'
        + '<td>' + escapeHtml(t.state) + '</td>'
        + '<td>' + t.step_count + '</td>'
        + '<td>' + t.total_tokens + '</td>'
        + '<td>' + formatDate(t.created_at) + '</td>'
        + '</tr>';
    }
    html += '</tbody></table></div>';
  }

  detail.innerHTML = html;
}

// --- Gateway status widget ---

let gatewayStatusInterval = null;

function startGatewayStatusPolling() {
  fetchGatewayStatus();
  gatewayStatusInterval = setInterval(function() {
    if (document.hidden) return; // L7: no background polling in hidden tabs
    fetchGatewayStatus();
  }, 30000);
}

function formatTokenCount(n) {
  if (n == null || n === 0) return '0';
  if (n >= 1000000) return (n / 1000000).toFixed(1) + 'M';
  if (n >= 1000) return (n / 1000).toFixed(1) + 'k';
  return '' + n;
}

function formatCost(costStr) {
  if (!costStr) return '$0.00';
  var n = parseFloat(costStr);
  if (n < 0.01) return '$' + n.toFixed(4);
  return '$' + n.toFixed(2);
}

function shortModelName(model) {
  // Strip provider prefix and shorten common model names
  var m = model.indexOf('/') >= 0 ? model.split('/').pop() : model;
  // Shorten dated suffixes
  m = m.replace(/-20\d{6}$/, '');
  return m;
}

function fetchGatewayStatus() {
  apiFetch('/api/gateway/status').then(function(data) {
    // Update restart button visibility
    restartEnabled = data.restart_enabled || false;
    updateRestartButtonVisibility();

    var popover = document.getElementById('gateway-popover');
    var html = '';

    // Version
    if (data.version) {
      html += '<div class="gw-section-label">LunarWing v' + escapeHtml(data.version) + '</div>';
      html += '<div class="gw-divider"></div>';
    }

    // Connection info
    html += '<div class="gw-section-label">' + I18n.t('dashboard.connections') + '</div>';
    html += '<div class="gw-stat"><span>' + I18n.t('dashboard.sse') + '</span><span>' + (data.sse_connections || 0) + '</span></div>';
    html += '<div class="gw-stat"><span>' + I18n.t('dashboard.websocket') + '</span><span>' + (data.ws_connections || 0) + '</span></div>';
    html += '<div class="gw-stat"><span>' + I18n.t('dashboard.uptime') + '</span><span>' + formatDuration(data.uptime_secs) + '</span></div>';

    // Cost tracker
    if (data.daily_cost != null) {
      html += '<div class="gw-divider"></div>';
      html += '<div class="gw-section-label">' + I18n.t('dashboard.costToday') + '</div>';
      html += '<div class="gw-stat"><span>' + I18n.t('dashboard.spent') + '</span><span>' + formatCost(data.daily_cost) + '</span></div>';
      if (data.actions_this_hour != null) {
        html += '<div class="gw-stat"><span>' + I18n.t('dashboard.actionsPerHour') + '</span><span>' + data.actions_this_hour + '</span></div>';
      }
    }

    // Per-model token usage
    if (data.model_usage && data.model_usage.length > 0) {
      html += '<div class="gw-divider"></div>';
      html += '<div class="gw-section-label">Token Usage</div>';
      data.model_usage.sort(function(a, b) {
        return (b.input_tokens + b.output_tokens) - (a.input_tokens + a.output_tokens);
      });
      for (var i = 0; i < data.model_usage.length; i++) {
        var m = data.model_usage[i];
        var name = escapeHtml(shortModelName(m.model));
        html += '<div class="gw-model-row">'
          + '<span class="gw-model-name">' + name + '</span>'
          + '<span class="gw-model-cost">' + escapeHtml(formatCost(m.cost)) + '</span>'
          + '</div>';
        html += '<div class="gw-token-detail">'
          + '<span>in: ' + formatTokenCount(m.input_tokens) + '</span>'
          + '<span>out: ' + formatTokenCount(m.output_tokens) + '</span>'
          + '</div>';
      }
    }

    popover.innerHTML = html;
  }).catch(function() {});
}

// L6: popovers must be reachable on touch and keyboard, not hover-only.
// The triggers stay <div>s because the TEE popover nests an interactive
// copy button (invalid inside <button>), so they get button semantics:
// role/tabindex/aria-expanded, click toggle, keyboard open, Escape close.
function setupPopoverTrigger(triggerId, popoverId, onOpen) {
  const trigger = document.getElementById(triggerId);
  const popover = document.getElementById(popoverId);
  if (!trigger || !popover) return;
  trigger.setAttribute('role', 'button');
  trigger.setAttribute('tabindex', '0');
  trigger.setAttribute('aria-expanded', 'false');
  trigger.setAttribute('aria-controls', popoverId);

  const open = () => {
    if (onOpen) onOpen();
    popover.classList.add('visible');
    trigger.setAttribute('aria-expanded', 'true');
  };
  const close = () => {
    popover.classList.remove('visible');
    trigger.setAttribute('aria-expanded', 'false');
  };
  const toggle = () => {
    if (popover.classList.contains('visible')) close(); else open();
  };

  let pointerDown = false;
  trigger.addEventListener('pointerdown', () => { pointerDown = true; });
  trigger.addEventListener('mouseenter', open);
  trigger.addEventListener('mouseleave', close);
  trigger.addEventListener('click', (e) => {
    // Don't toggle when interacting with content inside the popover
    if (popover.contains(e.target)) return;
    toggle();
  });
  trigger.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); toggle(); }
    if (e.key === 'Escape') close();
  });
  trigger.addEventListener('focus', () => {
    // Only open on keyboard focus; pointer clicks toggle via the click handler
    if (!pointerDown) open();
    pointerDown = false;
  });
  trigger.addEventListener('blur', (e) => {
    if (e.relatedTarget && trigger.contains(e.relatedTarget)) return;
    close();
  });
}

// Show/hide popover on hover, focus, or tap (L6)
setupPopoverTrigger('gateway-status-trigger', 'gateway-popover');

// --- TEE attestation ---

let teeInfo = null;
let teeReportCache = null;
let teeReportLoading = false;

function teeApiBase() {
    var hostname = window.location.hostname;
    // Skip IP addresses (IPv4 and IPv6) and localhost
    if (hostname === "localhost" || /^(?:(?:25[0-5]|2[0-4][0-9]|[01]?[0-9][0-9]?)\.){3}(?:25[0-5]|2[0-4][0-9]|[01]?[0-9][0-9]?)$/.test(hostname) || hostname.indexOf(":") !== -1) {
        return null;
    }
    var parts = hostname.split(".");
    if (parts.length < 2) return null;
    var domain = parts.slice(1).join(".");
    return window.location.protocol + "//api." + domain;
}

function teeInstanceName() {
  return window.location.hostname.split('.')[0];
}

function checkTeeStatus() {
  var base = teeApiBase();
  if (!base) return;
  var name = teeInstanceName();
  try {
    fetch(base + '/instances/' + encodeURIComponent(name) + '/attestation').then(function(res) {
      if (!res.ok) throw new Error(res.status);
      return res.json();
    }).then(function(data) {
      teeInfo = data;
      document.getElementById('tee-shield').style.display = 'flex';
    }).catch(function(err) {
      console.warn('Failed to fetch TEE attestation:', err);
    });
  } catch (e) {
    console.warn("Failed to check TEE status:", e);
  }
}

function fetchTeeReport() {
  if (teeReportCache) {
    renderTeePopover(teeReportCache);
    return;
  }
  if (teeReportLoading) return;
  teeReportLoading = true;
  var base = teeApiBase();
  if (!base) return;
  var popover = document.getElementById('tee-popover');
  popover.innerHTML = '<div class="tee-popover-loading">Loading attestation report...</div>';
  fetch(base + '/attestation/report').then(function(res) {
    if (!res.ok) throw new Error(res.status);
    return res.json();
  }).then(function(data) {
    teeReportCache = data;
    renderTeePopover(data);
  }).catch(function() {
    popover.innerHTML = '<div class="tee-popover-loading">Could not load attestation report</div>';
  }).finally(function() {
    teeReportLoading = false;
  });
}

function renderTeePopover(report) {
  var popover = document.getElementById('tee-popover');
  var digest = (teeInfo && teeInfo.image_digest) || 'N/A';
  var fingerprint = report.tls_certificate_fingerprint || 'N/A';
  var reportData = report.report_data || '';
  var vmConfig = report.vm_config || 'N/A';
  var truncated = reportData.length > 32 ? reportData.slice(0, 32) + '...' : reportData;
  popover.innerHTML = '<div class="tee-popover-title">'
    + '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg>'
    + 'TEE Attestation</div>'
    + '<div class="tee-field"><div class="tee-field-label">Image Digest</div>'
    + '<div class="tee-field-value">' + escapeHtml(digest) + '</div></div>'
    + '<div class="tee-field"><div class="tee-field-label">TLS Certificate Fingerprint</div>'
    + '<div class="tee-field-value">' + escapeHtml(fingerprint) + '</div></div>'
    + '<div class="tee-field"><div class="tee-field-label">Report Data</div>'
    + '<div class="tee-field-value">' + escapeHtml(truncated) + '</div></div>'
    + '<div class="tee-field"><div class="tee-field-label">VM Config</div>'
    + '<div class="tee-field-value">' + escapeHtml(vmConfig) + '</div></div>'
    + '<div class="tee-popover-actions">'
    + '<button class="tee-btn-copy" data-action="copy-tee-report">Copy Full Report</button></div>';
}

function copyTeeReport() {
  if (!teeReportCache) return;
  var combined = Object.assign({}, teeReportCache, teeInfo || {});
  navigator.clipboard.writeText(JSON.stringify(combined, null, 2)).then(function() {
    showToast('Attestation report copied', 'success');
  }).catch(function() {
    showToast('Failed to copy report', 'error');
  });
}

// Show/hide TEE popover on hover, focus, or tap; fetches the report on open (L6)
setupPopoverTrigger('tee-shield', 'tee-popover', fetchTeeReport);

// --- Extension install ---

function installWasmExtension() {
  var name = document.getElementById('wasm-install-name').value.trim();
  if (!name) {
    showToast('Extension name is required', 'error');
    return;
  }
  var url = document.getElementById('wasm-install-url').value.trim();
  if (!url) {
    showToast('URL to .tar.gz bundle is required', 'error');
    return;
  }

  apiFetch('/api/extensions/install', {
    method: 'POST',
    body: { name: name, url: url, kind: 'wasm_tool' },
  }).then(function(res) {
    if (res.success) {
      showToast('Installed ' + name, 'success');
      document.getElementById('wasm-install-name').value = '';
      document.getElementById('wasm-install-url').value = '';
      loadExtensions();
    } else {
      showToast('Install failed: ' + (res.message || 'unknown error'), 'error');
    }
  }).catch(function(err) {
    showToast('Install failed: ' + err.message, 'error');
  });
}

function addMcpServer() {
  var name = document.getElementById('mcp-install-name').value.trim();
  if (!name) {
    showToast('Server name is required', 'error');
    return;
  }

  var activeTransport = document.querySelector('.mcp-transport-option.active');
  var transport = activeTransport ? activeTransport.dataset.mcpTransport : 'http';
  var placement = document.getElementById('mcp-install-placement').value;
  var body = { name: name, kind: 'mcp_server', transport: transport, placement: placement };

  if (transport === 'http') {
    var url = document.getElementById('mcp-install-url').value.trim();
    if (!url) {
      showToast('MCP server URL is required', 'error');
      return;
    }
    body.url = url;
  } else {
    var command = document.getElementById('mcp-install-command').value.trim();
    if (!command) {
      showToast('MCP server command is required', 'error');
      return;
    }

    var args = document.getElementById('mcp-install-args').value
      .split(/\r?\n/)
      .map(function(line) { return line.trim(); })
      .filter(Boolean);
    var env = {};
    var envLines = document.getElementById('mcp-install-env').value.split(/\r?\n/);
    for (var i = 0; i < envLines.length; i++) {
      var line = envLines[i].trim();
      if (!line) continue;
      var separator = line.indexOf('=');
      var key = separator >= 0 ? line.slice(0, separator).trim() : '';
      if (!key) {
        showToast('Environment line ' + (i + 1) + ' must use KEY=VALUE', 'error');
        return;
      }
      if (Object.prototype.hasOwnProperty.call(env, key)) {
        showToast('Environment variable ' + key + ' is duplicated', 'error');
        return;
      }
      env[key] = line.slice(separator + 1);
    }
    var envSecrets = {};
    var secretEnvLines = document.getElementById('mcp-install-env-secrets').value.split(/\r?\n/);
    for (var j = 0; j < secretEnvLines.length; j++) {
      var secretLine = secretEnvLines[j].trim();
      if (!secretLine) continue;
      var secretSeparator = secretLine.indexOf('=');
      var envName = secretSeparator >= 0 ? secretLine.slice(0, secretSeparator).trim() : '';
      var secretName = secretSeparator >= 0 ? secretLine.slice(secretSeparator + 1).trim() : '';
      if (!envName || !secretName) {
        showToast('Secret environment line ' + (j + 1) + ' must use KEY=SECRET_NAME', 'error');
        return;
      }
      if (Object.prototype.hasOwnProperty.call(envSecrets, envName)) {
        showToast('Secret environment variable ' + envName + ' is duplicated', 'error');
        return;
      }
      if (Object.prototype.hasOwnProperty.call(env, envName)) {
        showToast('Environment variable ' + envName + ' cannot have both a plain value and a secret reference', 'error');
        return;
      }
      envSecrets[envName] = secretName;
    }
    body.command = command;
    body.args = args;
    body.env = env;
    body.env_secrets = envSecrets;
  }

  apiFetch('/api/extensions/install', {
    method: 'POST',
    body: body,
  }).then(function(res) {
    if (res.success) {
      showToast('Added MCP server ' + name, 'success');
      resetMcpInstallForm();
      loadMcpServers();
    } else {
      showToast('Failed to add MCP server: ' + (res.message || 'unknown error'), 'error');
    }
  }).catch(function(err) {
    showToast('Failed to add MCP server: ' + err.message, 'error');
  });
}

function setMcpInstallTransport(transport) {
  var placement = document.getElementById('mcp-install-placement').value;
  if (placement === 'job_worker') transport = 'stdio';
  document.querySelectorAll('.mcp-transport-option').forEach(function(button) {
    var selected = button.dataset.mcpTransport === transport;
    button.classList.toggle('active', selected);
    button.setAttribute('aria-pressed', selected ? 'true' : 'false');
  });
  document.getElementById('mcp-http-fields').hidden = transport !== 'http';
  document.getElementById('mcp-stdio-fields').hidden = transport !== 'stdio';
}

function setMcpInstallPlacement(placement) {
  var worker = placement === 'job_worker';
  var httpButton = document.querySelector('[data-mcp-transport="http"]');
  httpButton.disabled = worker;
  document.getElementById('mcp-worker-placement-warning').hidden = !worker;
  document.getElementById('mcp-secret-env-warning').textContent = worker
    ? 'Secret values are decrypted for each job and exposed only to its job-local MCP process. Install trusted code only.'
    : I18n.t('mcp.secretEnvWarning');
  if (worker) setMcpInstallTransport('stdio');
}

function resetMcpInstallForm() {
  ['mcp-install-name', 'mcp-install-url', 'mcp-install-command', 'mcp-install-args', 'mcp-install-env', 'mcp-install-env-secrets']
    .forEach(function(id) { document.getElementById(id).value = ''; });
  document.getElementById('mcp-install-placement').value = 'host';
  setMcpInstallPlacement('host');
  setMcpInstallTransport('http');
}

// --- Skills ---

function loadSkills() {
  var skillsList = document.getElementById('skills-list');
  skillsList.innerHTML = renderCardsSkeleton(3);
  apiFetch('/api/skills').then(function(data) {
    if (!data.skills || data.skills.length === 0) {
      skillsList.innerHTML = '<div class="empty-state">' + I18n.t('skills.noInstalled') + '</div>';
      return;
    }
    skillsList.innerHTML = '';
    for (var i = 0; i < data.skills.length; i++) {
      skillsList.appendChild(renderSkillCard(data.skills[i]));
    }
  }).catch(function(err) {
    skillsList.innerHTML = '<div class="empty-state">' + I18n.t('skills.loadFailed', {message: escapeHtml(err.message)}) + '</div>';
  });
}

function renderSkillCard(skill) {
  var card = document.createElement('div');
  card.className = 'ext-card state-active';

  var header = document.createElement('div');
  header.className = 'ext-header';

  var name = document.createElement('span');
  name.className = 'ext-name';
  name.textContent = skill.name;
  header.appendChild(name);

  var trust = document.createElement('span');
  var trustClass = skill.trust.toLowerCase() === 'trusted' ? 'trust-trusted' : 'trust-installed';
  trust.className = 'skill-trust ' + trustClass;
  trust.textContent = skill.trust;
  header.appendChild(trust);

  var version = document.createElement('span');
  version.className = 'skill-version';
  version.textContent = 'v' + skill.version;
  header.appendChild(version);

  card.appendChild(header);

  var desc = document.createElement('div');
  desc.className = 'ext-desc';
  desc.textContent = skill.description;
  card.appendChild(desc);

  if (skill.keywords && skill.keywords.length > 0) {
    var kw = document.createElement('div');
    kw.className = 'ext-keywords';
    kw.textContent = I18n.t('skills.activatesOn') + ': ' + skill.keywords.join(', ');
    card.appendChild(kw);
  }

  var actions = document.createElement('div');
  actions.className = 'ext-actions';

  // B-3: Publish action for trusted skills (publish-eligible ones — the bridge
  // enforces confidence/usage gates server-side). Only trusted skills may be
  // published; Installed (read-only external) skills never are.
  if (skill.trust.toLowerCase() === 'trusted') {
    var publishBtn = document.createElement('button');
    publishBtn.className = 'btn-ext';
    publishBtn.textContent = I18n.t('skills.publish');
    publishBtn.title = I18n.t('skills.publishTitle');
    publishBtn.addEventListener('click', function() { publishSkill(skill); });
    actions.appendChild(publishBtn);
  }

  // Only show Remove for registry-installed skills, not user-placed trusted skills
  if (skill.trust.toLowerCase() !== 'trusted') {
    var removeBtn = document.createElement('button');
    removeBtn.className = 'btn-ext remove';
    removeBtn.textContent = I18n.t('skills.remove');
    removeBtn.addEventListener('click', function() { removeSkill(skill.name); });
    actions.appendChild(removeBtn);
  }

  card.appendChild(actions);
  return card;
}

// B-3: publish a trusted skill to the registry. Prompts for slug + version;
// the bridge enforces eligibility (Trusted + proven confidence/usage) and
// leak-scans before sending. Requires CLAWHUB_TOKEN to be set server-side.
function publishSkill(skill) {
  showPromptModal(I18n.t('skills.publishTitle'), [
    { key: 'slug', label: I18n.t('skills.publishSlugPrompt'), value: skill.name },
    { key: 'version', label: I18n.t('skills.publishVersionPrompt'), value: '1.0.0' },
  ], function(values) {
    var slug = values.slug;
    var version = values.version;
    // The publish endpoint takes the engine V2 doc_id, but the skills list (v1)
    // only carries the name. For now the publish flow is wired through the
    // engine store; a doc_id lookup by name would require an extra endpoint.
    // Until then, surface a clear message pointing to the proposals surface.
    apiFetch('/api/skills/publish/' + encodeURIComponent(skill.doc_id || skill.name), {
      method: 'POST',
      headers: {'Content-Type': 'application/json'},
      body: JSON.stringify({slug: slug, version: version, changelog: '', tags: []}),
    }).then(function(resp) {
      if (resp && resp.ok) {
        showToast(I18n.t('skills.publishOk', {slug: slug, version: version}), 'success');
      } else {
        showToast((resp && resp.error) || I18n.t('skills.publishFailed'), 'error');
      }
    }).catch(function(err) {
      showToast(I18n.t('skills.publishFailed') + ': ' + err.message, 'error');
    });
  });
}

// --- Skill proposals (B-1 patch / B-2 prune / B-3 update) ---
// A unified, kind-discriminated proposals panel. The maintenance/skill loops
// stage proposals; the operator reviews each here and approves (applies) or
// rejects (discards). Patches show a diff; prunes show deadness evidence;
// updates show the newer registry version.

function loadSkillPatches() {
  var list = document.getElementById('skill-patches-list');
  if (!list) return;
  list.innerHTML = renderCardsSkeleton(1);
  apiFetch('/api/skills/proposals').then(function(data) {
    var proposals = (data && data.proposals) || [];
    if (proposals.length === 0) {
      list.innerHTML = '<div class="empty-state">' + I18n.t('skills.patchesNone') + '</div>';
      return;
    }
    list.innerHTML = '';
    for (var i = 0; i < proposals.length; i++) {
      list.appendChild(renderSkillProposalCard(proposals[i]));
    }
  }).catch(function(err) {
    list.innerHTML = '<div class="empty-state">' + I18n.t('skills.patchesLoadFailed', {message: escapeHtml(err.message)}) + '</div>';
  });
}

function renderSkillProposalCard(proposal) {
  var kind = proposal.kind || 'patch';
  var card = document.createElement('div');
  // Prune/update proposals are destructive/critical by nature — mark them.
  card.className = 'ext-card ' + (kind === 'patch' ? 'state-active' : 'state-pending');

  var header = document.createElement('div');
  header.className = 'ext-header';

  var name = document.createElement('span');
  name.className = 'ext-name';
  name.textContent = proposal.skill_name;
  header.appendChild(name);

  // Kind badge.
  var badge = document.createElement('span');
  badge.className = 'skill-version skill-proposal-kind';
  badge.textContent = I18n.t('skills.proposalKind.' + kind);
  header.appendChild(badge);

  // Patch: show the version arrow.
  if (kind === 'patch') {
    var version = document.createElement('span');
    version.className = 'skill-version';
    version.textContent = 'v' + proposal.current_version + ' → v' + (proposal.current_version + 1);
    header.appendChild(version);
  }

  card.appendChild(header);

  // Confidence / usage evidence (patch and prune carry it).
  if (proposal.confidence_at_staging !== undefined && proposal.confidence_at_staging !== null) {
    var meta = document.createElement('div');
    meta.className = 'ext-keywords';
    var confPct = Math.round((proposal.confidence_at_staging || 0) * 100);
    var evidence = I18n.t('skills.patchConfidence', {pct: confPct});
    if (proposal.usage_count_at_staging !== undefined && proposal.usage_count_at_staging !== null) {
      evidence += ' · ' + I18n.t('skills.usageCount', {n: proposal.usage_count_at_staging});
    }
    meta.textContent = evidence;
    card.appendChild(meta);
  }

  // Update: show the newer version available.
  if (kind === 'update' && proposal.registry_version_available) {
    var upd = document.createElement('div');
    upd.className = 'ext-keywords';
    upd.textContent = I18n.t('skills.updateAvailable', {version: proposal.registry_version_available});
    card.appendChild(upd);
  }

  // Reason / diagnosis.
  if (proposal.reason) {
    var reason = document.createElement('div');
    reason.className = 'ext-desc';
    reason.textContent = proposal.reason;
    card.appendChild(reason);
  }

  // Diff preview (patch only, monospace, escaped).
  if (kind === 'patch' && proposal.diff) {
    var diff = document.createElement('pre');
    diff.className = 'skill-patch-diff';
    diff.textContent = proposal.diff;
    card.appendChild(diff);
  }

  var actions = document.createElement('div');
  actions.className = 'ext-actions';

  var approveBtn = document.createElement('button');
  approveBtn.className = 'btn-ext';
  // Per-kind approve label.
  var approveKey = kind === 'prune' ? 'skills.pruneApprove'
    : kind === 'update' ? 'skills.updateApprove'
    : 'skills.patchApprove';
  approveBtn.textContent = I18n.t(approveKey);
  approveBtn.addEventListener('click', function() { resolveSkillProposal(proposal.doc_id, kind, 'approve'); });
  actions.appendChild(approveBtn);

  var rejectBtn = document.createElement('button');
  rejectBtn.className = 'btn-ext remove';
  rejectBtn.textContent = I18n.t('skills.patchReject');
  rejectBtn.addEventListener('click', function() { resolveSkillProposal(proposal.doc_id, kind, 'reject'); });
  actions.appendChild(rejectBtn);

  card.appendChild(actions);
  return card;
}

function resolveSkillProposal(docId, kind, action) {
  apiFetch('/api/skills/proposals/' + encodeURIComponent(docId) + '/' + action, {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({kind: kind}),
  }).then(function(resp) {
    if (resp && resp.success === false) {
      showToast(resp.message || I18n.t('skills.patchActionFailed'), 'error');
    } else {
      showToast(resp && resp.message ? resp.message : I18n.t('skills.patchActionOk'), 'success');
    }
    loadSkillPatches();
    loadSkills();
  }).catch(function(err) {
    showToast(I18n.t('skills.patchActionFailed') + ': ' + err.message, 'error');
  });
}

function searchClawHub() {
  var input = document.getElementById('skill-search-input');
  var query = input.value.trim();
  if (!query) return;

  var resultsDiv = document.getElementById('skill-search-results');
  resultsDiv.innerHTML = '<div class="empty-state">' + I18n.t('skills.searching') + '</div>';

  apiFetch('/api/skills/search', {
    method: 'POST',
    body: { query: query },
  }).then(function(data) {
    resultsDiv.innerHTML = '';

    // Show registry error as a warning banner if present
    if (data.catalog_error) {
      var warning = document.createElement('div');
      warning.className = 'empty-state';
      warning.style.color = '#f0ad4e';
      warning.style.borderLeft = '3px solid #f0ad4e';
      warning.style.paddingLeft = '12px';
      warning.style.marginBottom = '16px';
      warning.textContent = I18n.t('skills.registryError', {message: data.catalog_error});
      resultsDiv.appendChild(warning);
    }

    // Show catalog results
    if (data.catalog && data.catalog.length > 0) {
      // Build a set of installed skill names for quick lookup
      var installedNames = {};
      if (data.installed) {
        for (var j = 0; j < data.installed.length; j++) {
          installedNames[data.installed[j].name] = true;
        }
      }

      for (var i = 0; i < data.catalog.length; i++) {
        var card = renderCatalogSkillCard(data.catalog[i], installedNames);
        card.style.animationDelay = (i * 0.06) + 's';
        resultsDiv.appendChild(card);
      }
    }

    // Show matching installed skills too
    if (data.installed && data.installed.length > 0) {
      for (var k = 0; k < data.installed.length; k++) {
        var installedCard = renderSkillCard(data.installed[k]);
        installedCard.style.animationDelay = ((data.catalog ? data.catalog.length : 0) + k) * 0.06 + 's';
        installedCard.classList.add('skill-search-result');
        resultsDiv.appendChild(installedCard);
      }
    }

    if (resultsDiv.children.length === 0) {
      resultsDiv.innerHTML = '<div class="empty-state">' + I18n.t('skills.noResults', {query: escapeHtml(query)}) + '</div>';
    }
  }).catch(function(err) {
    resultsDiv.innerHTML = '<div class="empty-state">' + I18n.t('skills.searchFailed', {message: escapeHtml(err.message)}) + '</div>';
  });
}

function renderCatalogSkillCard(entry, installedNames) {
  var card = document.createElement('div');
  card.className = 'ext-card ext-available skill-search-result';

  var header = document.createElement('div');
  header.className = 'ext-header';

  var name = document.createElement('a');
  name.className = 'ext-name';
  name.textContent = entry.name || entry.slug;
  name.href = 'https://clawhub.ai/skills/' + encodeURIComponent(entry.slug);
  name.target = '_blank';
  name.rel = 'noopener';
  name.style.textDecoration = 'none';
  name.style.color = 'inherit';
  name.title = 'View on ClawHub';
  header.appendChild(name);

  if (entry.version) {
    var version = document.createElement('span');
    version.className = 'skill-version';
    version.textContent = 'v' + entry.version;
    header.appendChild(version);
  }

  card.appendChild(header);

  if (entry.description) {
    var desc = document.createElement('div');
    desc.className = 'ext-desc';
    desc.textContent = entry.description;
    card.appendChild(desc);
  }

  // Metadata row: owner, stars, downloads, recency
  var meta = document.createElement('div');
  meta.className = 'ext-meta';
  meta.style.fontSize = '11px';
  meta.style.color = '#888';
  meta.style.marginTop = '6px';

  function addMetaSep() {
    if (meta.children.length > 0) {
      meta.appendChild(document.createTextNode(' \u00b7 '));
    }
  }

  if (entry.owner) {
    var ownerSpan = document.createElement('span');
    ownerSpan.textContent = 'by ' + entry.owner;
    meta.appendChild(ownerSpan);
  }

  if (entry.stars != null) {
    addMetaSep();
    var starsSpan = document.createElement('span');
    starsSpan.textContent = entry.stars + ' stars';
    meta.appendChild(starsSpan);
  }

  if (entry.downloads != null) {
    addMetaSep();
    var dlSpan = document.createElement('span');
    dlSpan.textContent = formatCompactNumber(entry.downloads) + ' downloads';
    meta.appendChild(dlSpan);
  }

  if (entry.updatedAt) {
    var ago = formatTimeAgo(entry.updatedAt);
    if (ago) {
      addMetaSep();
      var updatedSpan = document.createElement('span');
      updatedSpan.textContent = 'updated ' + ago;
      meta.appendChild(updatedSpan);
    }
  }

  if (meta.children.length > 0) {
    card.appendChild(meta);
  }

  var actions = document.createElement('div');
  actions.className = 'ext-actions';

  var slug = entry.slug || entry.name;
  var isInstalled = installedNames[entry.name] || installedNames[slug];

  if (isInstalled) {
    var label = document.createElement('span');
    label.className = 'ext-active-label';
    label.textContent = I18n.t('status.installed');
    actions.appendChild(label);
  } else {
    var installBtn = document.createElement('button');
    installBtn.className = 'btn-ext install';
    installBtn.textContent = I18n.t('extensions.install');
    installBtn.addEventListener('click', (function(s, version, owner, btn) {
      return function() {
        showConfirmModal(I18n.t('skills.confirmInstallHub', { name: s }), '', function() {
          btn.disabled = true;
          btn.textContent = I18n.t('extensions.installing');
          installSkill(s, null, btn, version, owner);
        }, I18n.t('extensions.install'), 'btn-primary');
      };
    })(slug, entry.version, entry.owner, installBtn));
    actions.appendChild(installBtn);
  }

  card.appendChild(actions);
  return card;
}

function formatCompactNumber(n) {
  if (n >= 1000000) return (n / 1000000).toFixed(1) + 'M';
  if (n >= 1000) return (n / 1000).toFixed(1) + 'K';
  return '' + n;
}

function formatTimeAgo(epochMs) {
  var now = Date.now();
  var diff = now - epochMs;
  if (diff < 0) return null;
  var minutes = Math.floor(diff / 60000);
  if (minutes < 60) return minutes <= 1 ? 'just now' : minutes + 'm ago';
  var hours = Math.floor(minutes / 60);
  if (hours < 24) return hours + 'h ago';
  var days = Math.floor(hours / 24);
  if (days < 30) return days + 'd ago';
  var months = Math.floor(days / 30);
  if (months < 12) return months + 'mo ago';
  return Math.floor(months / 12) + 'y ago';
}

function installSkill(nameOrSlug, url, btn, version, publisher) {
  var body = { name: nameOrSlug, slug: nameOrSlug };
  if (url) body.url = url;
  if (version) body.version = version;
  if (publisher) body.publisher = publisher;

  apiFetch('/api/skills/install', {
    method: 'POST',
    headers: { 'X-Confirm-Action': 'true' },
    body: body,
  }).then(function(res) {
    if (res.success) {
      showToast(I18n.t('skills.installedSuccess', {name: nameOrSlug}), 'success');
    } else {
      showToast('Install failed: ' + (res.message || 'unknown error'), 'error');
    }
    loadSkills();
    if (btn) { btn.disabled = false; btn.textContent = 'Install'; }
  }).catch(function(err) {
    showToast('Install failed: ' + err.message, 'error');
    if (btn) { btn.disabled = false; btn.textContent = 'Install'; }
  });
}

function removeSkill(name) {
  showConfirmModal(I18n.t('skills.confirmRemove', { name: name }), '', function() {
    apiFetch('/api/skills/' + encodeURIComponent(name), {
      method: 'DELETE',
      headers: { 'X-Confirm-Action': 'true' },
    }).then(function(res) {
      if (res.success) {
        showToast(I18n.t('skills.removed', { name: name }), 'success');
      } else {
        showToast(I18n.t('skills.removeFailed', { message: res.message || 'unknown error' }), 'error');
      }
      loadSkills();
    }).catch(function(err) {
      showToast(I18n.t('skills.removeFailed', { message: err.message }), 'error');
    });
  }, I18n.t('common.remove'), 'btn-danger');
}

function installSkillFromForm() {
  var name = document.getElementById('skill-install-name').value.trim();
  if (!name) { showToast('Skill name is required', 'error'); return; }
  var url = document.getElementById('skill-install-url').value.trim() || null;
  if (url && !url.startsWith('https://')) {
    showToast('URL must use HTTPS', 'error');
    return;
  }
  showConfirmModal(I18n.t('skills.confirmInstall', { name: name }), '', function() {
    installSkill(name, url, null);
    document.getElementById('skill-install-name').value = '';
    document.getElementById('skill-install-url').value = '';
  }, I18n.t('extensions.install'), 'btn-primary');
}

// Wire up Enter key on search input
document.getElementById('skill-search-input').addEventListener('keydown', function(e) {
  if (e.key === 'Enter') searchClawHub();
});

// --- Keyboard shortcuts ---

document.addEventListener('keydown', (e) => {
  const mod = e.metaKey || e.ctrlKey;
  const tag = (e.target.tagName || '').toLowerCase();
  const inInput = tag === 'input' || tag === 'textarea';

  // Mod+1-5: switch tabs
  if (mod && e.key >= '1' && e.key <= '5') {
    e.preventDefault();
    const tabs = ['chat', 'memory', 'jobs', 'routines', 'settings'];
    const idx = parseInt(e.key) - 1;
    if (tabs[idx]) switchTab(tabs[idx]);
    return;
  }

  // Mod+K: focus chat input or memory search
  if (mod && e.key === 'k') {
    e.preventDefault();
    if (currentTab === 'memory') {
      document.getElementById('memory-search').focus();
    } else {
      document.getElementById('chat-input').focus();
    }
    return;
  }

  // Mod+N: new thread
  if (mod && e.key === 'n' && currentTab === 'chat') {
    e.preventDefault();
    createNewThread();
    return;
  }

  // Mod+/: toggle shortcuts overlay
  if (mod && e.key === '/') {
    e.preventDefault();
    toggleShortcutsOverlay();
    return;
  }

  // Escape: close modals, autocomplete, job detail, or blur input
  if (e.key === 'Escape') {
    const acEl = document.getElementById('slash-autocomplete');
    if (acEl && acEl.style.display !== 'none') {
      hideSlashAutocomplete();
      return;
    }
    // Close shortcuts overlay if open
    const shortcutsOverlay = document.getElementById('shortcuts-overlay');
    if (shortcutsOverlay?.style.display === 'flex') {
      shortcutsOverlay.style.display = 'none';
      return;
    }
    closeModals();
    if (currentJobId) {
      closeJobDetail();
    } else if (inInput) {
      e.target.blur();
    }
    return;
  }
});

// --- Settings Tab ---

document.querySelectorAll('.settings-subtab').forEach(function(btn) {
  btn.addEventListener('click', function() {
    switchSettingsSubtab(btn.getAttribute('data-settings-subtab'));
  });
});

function switchSettingsSubtab(subtab) {
  currentSettingsSubtab = subtab;
  document.querySelectorAll('.settings-subtab').forEach(function(b) {
    b.classList.toggle('active', b.getAttribute('data-settings-subtab') === subtab);
  });
  document.querySelectorAll('.settings-subpanel').forEach(function(p) {
    p.classList.toggle('active', p.id === 'settings-' + subtab);
  });
  // Clear search when switching subtabs so stale filters don't apply
  var searchInput = document.getElementById('settings-search-input');
  if (searchInput && searchInput.value) {
    searchInput.value = '';
    searchInput.dispatchEvent(new Event('input'));
  }
  // On mobile, drill into detail view
  if (window.innerWidth <= 768) {
    document.querySelector('.settings-layout').classList.add('settings-detail-active');
  }
  loadSettingsSubtab(subtab);
}

function settingsBack() {
  document.querySelector('.settings-layout').classList.remove('settings-detail-active');
}

function loadSettingsSubtab(subtab) {
  if (subtab === 'inference') loadInferenceSettings();
  else if (subtab === 'agent') loadAgentSettings();
  else if (subtab === 'prompts') PromptEditor.load();
  else if (subtab === 'channels') { loadChannelsStatus(); startPairingPoll(); }
  else if (subtab === 'networking') loadNetworkingSettings();
  else if (subtab === 'extensions') { loadExtensions(); startPairingPoll(); }
  else if (subtab === 'mcp') loadMcpServers();
  else if (subtab === 'skills') { loadSkills(); loadSkillPatches(); }
  if (subtab !== 'extensions' && subtab !== 'channels') stopPairingPoll();
}

// --- Structured Settings Definitions ---

var INFERENCE_SETTINGS = [
  {
    group: 'cfg.group.llm',
    settings: [
      { key: 'llm_backend', label: 'cfg.llm_backend.label', description: 'cfg.llm_backend.desc',
        type: 'select', options: ['lunarwing_cloud', 'ollama', 'openai_compatible', 'bedrock'] },
      { key: 'selected_model', label: 'cfg.selected_model.label', description: 'cfg.selected_model.desc', type: 'text' },
      { key: 'ollama_base_url', label: 'cfg.ollama_base_url.label', description: 'cfg.ollama_base_url.desc', type: 'text',
        showWhen: { key: 'llm_backend', value: 'ollama' } },
      { key: 'openai_compatible_base_url', label: 'cfg.openai_compatible_base_url.label', description: 'cfg.openai_compatible_base_url.desc', type: 'text',
        showWhen: { key: 'llm_backend', value: 'openai_compatible' } },
      { key: 'bedrock_region', label: 'cfg.bedrock_region.label', description: 'cfg.bedrock_region.desc', type: 'text',
        showWhen: { key: 'llm_backend', value: 'bedrock' } },
      { key: 'bedrock_cross_region', label: 'cfg.bedrock_cross_region.label', description: 'cfg.bedrock_cross_region.desc',
        type: 'select', options: ['us', 'eu', 'apac', 'global'],
        showWhen: { key: 'llm_backend', value: 'bedrock' } },
      { key: 'bedrock_profile', label: 'cfg.bedrock_profile.label', description: 'cfg.bedrock_profile.desc', type: 'text',
        showWhen: { key: 'llm_backend', value: 'bedrock' } },
    ]
  },
  {
    group: 'cfg.group.embeddings',
    settings: [
      { key: 'embeddings.enabled', label: 'cfg.embeddings_enabled.label', description: 'cfg.embeddings_enabled.desc', type: 'boolean' },
      { key: 'embeddings.provider', label: 'cfg.embeddings_provider.label', description: 'cfg.embeddings_provider.desc',
        type: 'select', options: ['openai', 'lunarwing_cloud', 'openai_compatible'] },
      { key: 'embeddings.base_url', label: 'cfg.embeddings_base_url.label', description: 'cfg.embeddings_base_url.desc', type: 'text',
        showWhen: { key: 'embeddings.provider', value: 'openai_compatible' } },
      { key: 'embeddings.model', label: 'cfg.embeddings_model.label', description: 'cfg.embeddings_model.desc', type: 'text' },
    ]
  },
];

var AGENT_SETTINGS = [
  {
    group: 'cfg.group.agent',
    settings: [
      { key: 'agent.name', label: 'cfg.agent_name.label', description: 'cfg.agent_name.desc', type: 'text' },
      { key: 'agent.max_parallel_jobs', label: 'cfg.agent_max_parallel_jobs.label', description: 'cfg.agent_max_parallel_jobs.desc', type: 'number' },
      { key: 'agent.job_timeout_secs', label: 'cfg.agent_job_timeout.label', description: 'cfg.agent_job_timeout.desc', type: 'number' },
      { key: 'agent.max_tool_iterations', label: 'cfg.agent_max_tool_iterations.label', description: 'cfg.agent_max_tool_iterations.desc', type: 'number' },
      { key: 'agent.use_planning', label: 'cfg.agent_use_planning.label', description: 'cfg.agent_use_planning.desc', type: 'boolean' },
      { key: 'agent.auto_approve_tools', label: 'cfg.agent_auto_approve.label', description: 'cfg.agent_auto_approve.desc', type: 'boolean' },
      { key: 'agent.default_timezone', label: 'cfg.agent_timezone.label', description: 'cfg.agent_timezone.desc', type: 'text' },
      { key: 'agent.session_idle_timeout_secs', label: 'cfg.agent_session_idle.label', description: 'cfg.agent_session_idle.desc', type: 'number' },
      { key: 'agent.stuck_threshold_secs', label: 'cfg.agent_stuck_threshold.label', description: 'cfg.agent_stuck_threshold.desc', type: 'number' },
      { key: 'agent.external_stuck_threshold_secs', label: 'cfg.agent_external_stuck_threshold.label', description: 'cfg.agent_external_stuck_threshold.desc', type: 'number' },
      { key: 'agent.max_repair_attempts', label: 'cfg.agent_max_repair.label', description: 'cfg.agent_max_repair.desc', type: 'number' },
      { key: 'agent.max_cost_per_day_cents', label: 'cfg.agent_max_cost.label', description: 'cfg.agent_max_cost.desc', type: 'number', min: 0 },
      { key: 'agent.max_actions_per_hour', label: 'cfg.agent_max_actions.label', description: 'cfg.agent_max_actions.desc', type: 'number', min: 0 },
      { key: 'agent.allow_local_tools', label: 'cfg.agent_allow_local.label', description: 'cfg.agent_allow_local.desc', type: 'boolean' },
    ]
  },
  {
    group: 'cfg.group.heartbeat',
    settings: [
      { key: 'heartbeat.enabled', label: 'cfg.heartbeat_enabled.label', description: 'cfg.heartbeat_enabled.desc', type: 'boolean' },
      { key: 'heartbeat.interval_secs', label: 'cfg.heartbeat_interval.label', description: 'cfg.heartbeat_interval.desc', type: 'number' },
      { key: 'heartbeat.notify_channel', label: 'cfg.heartbeat_notify_channel.label', description: 'cfg.heartbeat_notify_channel.desc', type: 'text' },
      { key: 'heartbeat.notify_user', label: 'cfg.heartbeat_notify_user.label', description: 'cfg.heartbeat_notify_user.desc', type: 'text' },
      { key: 'heartbeat.quiet_hours_start', label: 'cfg.heartbeat_quiet_start.label', description: 'cfg.heartbeat_quiet_start.desc', type: 'number', min: 0, max: 23 },
      { key: 'heartbeat.quiet_hours_end', label: 'cfg.heartbeat_quiet_end.label', description: 'cfg.heartbeat_quiet_end.desc', type: 'number', min: 0, max: 23 },
      { key: 'heartbeat.timezone', label: 'cfg.heartbeat_timezone.label', description: 'cfg.heartbeat_timezone.desc', type: 'text' },
    ]
  },
  {
    group: 'cfg.group.sandbox',
    settings: [
      { key: 'sandbox.enabled', label: 'cfg.sandbox_enabled.label', description: 'cfg.sandbox_enabled.desc', type: 'boolean' },
      { key: 'sandbox.policy', label: 'cfg.sandbox_policy.label', description: 'cfg.sandbox_policy.desc',
        type: 'select', options: ['readonly', 'workspace_write', 'full_access'] },
      { key: 'sandbox.timeout_secs', label: 'cfg.sandbox_timeout.label', description: 'cfg.sandbox_timeout.desc', type: 'number', min: 0 },
      { key: 'sandbox.memory_limit_mb', label: 'cfg.sandbox_memory.label', description: 'cfg.sandbox_memory.desc', type: 'number', min: 0 },
      { key: 'sandbox.image', label: 'cfg.sandbox_image.label', description: 'cfg.sandbox_image.desc', type: 'text' },
    ]
  },
  {
    group: 'cfg.group.routines',
    settings: [
      { key: 'routines.max_concurrent', label: 'cfg.routines_max_concurrent.label', description: 'cfg.routines_max_concurrent.desc', type: 'number', min: 0 },
      { key: 'routines.default_cooldown_secs', label: 'cfg.routines_cooldown.label', description: 'cfg.routines_cooldown.desc', type: 'number', min: 0 },
    ]
  },
  {
    group: 'cfg.group.safety',
    settings: [
      { key: 'safety.max_output_length', label: 'cfg.safety_max_output.label', description: 'cfg.safety_max_output.desc', type: 'number', min: 0 },
      { key: 'safety.injection_check_enabled', label: 'cfg.safety_injection_check.label', description: 'cfg.safety_injection_check.desc', type: 'boolean' },
    ]
  },
  {
    group: 'cfg.group.skills',
    settings: [
      { key: 'skills.max_active', label: 'cfg.skills_max_active.label', description: 'cfg.skills_max_active.desc', type: 'number', min: 0 },
      { key: 'skills.max_context_tokens', label: 'cfg.skills_max_tokens.label', description: 'cfg.skills_max_tokens.desc', type: 'number', min: 0 },
    ]
  },
  {
    group: 'cfg.group.search',
    settings: [
      { key: 'search.fusion_strategy', label: 'cfg.search_fusion.label', description: 'cfg.search_fusion.desc',
        type: 'select', options: ['rrf', 'weighted'] },
    ]
  },
];

function renderSettingsSkeleton(rows) {
  var html = '<div class="settings-group" style="border:none;background:none">';
  for (var i = 0; i < (rows || 5); i++) {
    var w1 = 100 + Math.floor(Math.random() * 60);
    var w2 = 140 + Math.floor(Math.random() * 60);
    html += '<div class="skeleton-row"><div class="skeleton-bar" style="width:' + w1 + 'px"></div><div class="skeleton-bar" style="width:' + w2 + 'px"></div></div>';
  }
  html += '</div>';
  return html;
}

function renderCardsSkeleton(count) {
  var html = '';
  for (var i = 0; i < (count || 3); i++) {
    html += '<div class="skeleton-card"><div class="skeleton-bar" style="width:60%;height:14px"></div><div class="skeleton-bar" style="width:90%;height:10px"></div><div class="skeleton-bar" style="width:40%;height:10px"></div></div>';
  }
  return html;
}

function renderSkeleton(type, count) {
  count = count || 3;
  var container = document.createElement('div');
  container.className = 'skeleton-container';
  for (var i = 0; i < count; i++) {
    var el = document.createElement('div');
    el.className = 'skeleton-' + type;
    el.innerHTML = '<div class="skeleton-bar shimmer"></div>';
    container.appendChild(el);
  }
  return container;
}

function loadInferenceSettings() {
  var container = document.getElementById('settings-inference-content');
  container.innerHTML = renderSettingsSkeleton(6);

  Promise.all([
    apiFetch('/api/settings/export'),
    apiFetch('/api/gateway/status').catch(function() { return {}; }),
    apiFetch('/v1/models').catch(function() { return { data: [] }; })
  ]).then(function(results) {
    var settings = results[0].settings || {};
    var status = results[1];
    var modelsData = results[2];
    var activeValues = {
      'llm_backend': status.llm_backend,
      'selected_model': status.llm_model
    };
    // Inject available model IDs as suggestions for the selected_model field
    var modelIds = (modelsData.data || []).map(function(m) { return m.id; }).filter(Boolean);
    if (modelIds.length > 0) {
      var llmGroup = INFERENCE_SETTINGS[0];
      for (var i = 0; i < llmGroup.settings.length; i++) {
        if (llmGroup.settings[i].key === 'selected_model') {
          llmGroup.settings[i].suggestions = modelIds;
          break;
        }
      }
    }
    container.innerHTML = '';
    renderStructuredSettingsInto(container, INFERENCE_SETTINGS, settings, activeValues);
  }).catch(function(err) {
    container.innerHTML = '<div class="empty-state">' + I18n.t('common.loadFailed') + ': '
      + escapeHtml(err.message) + '</div>';
  });
}

function loadAgentSettings() {
  loadStructuredSettings('settings-agent-content', AGENT_SETTINGS);
}

function loadStructuredSettings(containerId, settingsDefs) {
  var container = document.getElementById(containerId);
  container.innerHTML = renderSettingsSkeleton(8);

  apiFetch('/api/settings/export').then(function(data) {
    var settings = data.settings || {};
    container.innerHTML = '';
    renderStructuredSettingsInto(container, settingsDefs, settings, {});
  }).catch(function(err) {
    container.innerHTML = '<div class="empty-state">' + I18n.t('common.loadFailed') + ': '
      + escapeHtml(err.message) + '</div>';
  });
}

function renderStructuredSettingsInto(container, settingsDefs, settings, activeValues) {
    for (var gi = 0; gi < settingsDefs.length; gi++) {
      var groupDef = settingsDefs[gi];
      var group = document.createElement('div');
      group.className = 'settings-group';

      var title = document.createElement('div');
      title.className = 'settings-group-title';
      title.textContent = I18n.t(groupDef.group);
      group.appendChild(title);

      var rows = [];
      for (var si = 0; si < groupDef.settings.length; si++) {
        var def = groupDef.settings[si];
        var activeVal = activeValues ? activeValues[def.key] : undefined;
        var row = renderStructuredSettingsRow(def, settings[def.key], activeVal);
        if (def.showWhen) {
          row.setAttribute('data-show-when-key', def.showWhen.key);
          row.setAttribute('data-show-when-value', def.showWhen.value);
          var currentVal = settings[def.showWhen.key];
          if (currentVal === def.showWhen.value) {
            row.classList.remove('hidden');
          } else {
            row.classList.add('hidden');
          }
        }
        rows.push(row);
        group.appendChild(row);
      }

      container.appendChild(group);

      // Wire up showWhen reactivity for select fields in this group
      (function(groupRows, allSettings) {
        for (var ri = 0; ri < groupRows.length; ri++) {
          var sel = groupRows[ri].querySelector('.settings-select');
          if (sel) {
            sel.addEventListener('change', function() {
              var changedKey = this.getAttribute('data-setting-key');
              var changedVal = this.value;
              for (var rj = 0; rj < groupRows.length; rj++) {
                var whenKey = groupRows[rj].getAttribute('data-show-when-key');
                var whenVal = groupRows[rj].getAttribute('data-show-when-value');
                if (whenKey === changedKey) {
                  if (changedVal === whenVal) {
                    groupRows[rj].classList.remove('hidden');
                  } else {
                    groupRows[rj].classList.add('hidden');
                  }
                }
              }
            });
          }
        }
      })(rows, settings);
    }

    if (container.children.length === 0) {
      container.innerHTML = '<div class="empty-state">' + I18n.t('settings.noSettings') + '</div>';
    }
}

function renderStructuredSettingsRow(def, value, activeValue) {
  var row = document.createElement('div');
  row.className = 'settings-row';

  var labelWrap = document.createElement('div');
  labelWrap.className = 'settings-label-wrap';

  var label = document.createElement('div');
  label.className = 'settings-label';
  label.textContent = I18n.t(def.label);
  labelWrap.appendChild(label);

  if (def.description) {
    var desc = document.createElement('div');
    desc.className = 'settings-description';
    desc.textContent = I18n.t(def.description);
    labelWrap.appendChild(desc);
  }

  row.appendChild(labelWrap);

  var inputWrap = document.createElement('div');
  inputWrap.style.display = 'flex';
  inputWrap.style.alignItems = 'center';
  inputWrap.style.gap = '8px';

  var ariaLabel = I18n.t(def.label) + (def.description ? '. ' + I18n.t(def.description) : '');
  function formatSettingValue(raw) {
    if (Array.isArray(raw)) return raw.join(', ');
    if (raw === null || raw === undefined) return '';
    return String(raw);
  }

  var activeValueText = formatSettingValue(activeValue);
  var placeholderText = activeValueText ? I18n.t('settings.envValue', { value: activeValueText }) : (def.placeholder || I18n.t('settings.envDefault'));

  if (def.type === 'boolean') {
    var toggle = document.createElement('div');
    toggle.className = 'toggle-switch' + (value === 'true' || value === true ? ' on' : '');
    toggle.setAttribute('role', 'switch');
    toggle.setAttribute('aria-checked', value === 'true' || value === true ? 'true' : 'false');
    toggle.setAttribute('aria-label', ariaLabel);
    toggle.setAttribute('tabindex', '0');

    var savedIndicator = document.createElement('span');
    savedIndicator.className = 'settings-saved-indicator';
    savedIndicator.textContent = I18n.t('settings.saved');

    toggle.addEventListener('click', function() {
      var isOn = this.classList.toggle('on');
      this.setAttribute('aria-checked', isOn ? 'true' : 'false');
      saveSetting(def.key, isOn ? 'true' : 'false', savedIndicator);
    });
    toggle.addEventListener('keydown', function(e) {
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        this.click();
      }
    });
    inputWrap.appendChild(toggle);
    inputWrap.appendChild(savedIndicator);
  } else if (def.type === 'select' && def.options) {
    var sel = document.createElement('select');
    sel.className = 'settings-select';
    sel.setAttribute('data-setting-key', def.key);
    sel.setAttribute('aria-label', ariaLabel);
    var emptyOpt = document.createElement('option');
    emptyOpt.value = '';
    emptyOpt.textContent = activeValue ? '\u2014 ' + I18n.t('settings.envValue', { value: activeValue }) + ' \u2014' : '\u2014 ' + I18n.t('settings.useEnvDefault') + ' \u2014';
    if (!value && value !== false && value !== 0) emptyOpt.selected = true;
    sel.appendChild(emptyOpt);
    for (var oi = 0; oi < def.options.length; oi++) {
      var opt = document.createElement('option');
      opt.value = def.options[oi];
      opt.textContent = def.options[oi];
      if (String(value) === def.options[oi]) opt.selected = true;
      sel.appendChild(opt);
    }
    sel.addEventListener('change', (function(k, el) {
      return function() { saveSetting(k, el.value === '' ? null : el.value); };
    })(def.key, sel));
    inputWrap.appendChild(sel);
  } else if (def.type === 'number') {
    var numInp = document.createElement('input');
    numInp.type = 'number';
    numInp.step = '1';
    numInp.className = 'settings-input';
    numInp.setAttribute('aria-label', ariaLabel);
    numInp.value = (value === null || value === undefined) ? '' : value;
    if (!value && value !== 0) numInp.placeholder = placeholderText;
    if (def.min !== undefined) numInp.min = def.min;
    if (def.max !== undefined) numInp.max = def.max;
    numInp.addEventListener('change', (function(k, el) {
      return function() {
        if (el.value === '') return saveSetting(k, null);
        var parsed = parseInt(el.value, 10);
        if (isNaN(parsed)) return;
        el.value = parsed;
        saveSetting(k, parsed);
      };
    })(def.key, numInp));
    inputWrap.appendChild(numInp);
  } else if (def.type === 'list') {
    var listInp = document.createElement('input');
    listInp.type = 'text';
    listInp.className = 'settings-input';
    listInp.setAttribute('aria-label', ariaLabel);
    var listValue = '';
    if (Array.isArray(value)) listValue = value.join(', ');
    else if (typeof value === 'string') listValue = value;
    listInp.value = listValue;
    if (!listValue) listInp.placeholder = placeholderText;
    listInp.addEventListener('change', (function(k, el) {
      return function() {
        if (el.value.trim() === '') return saveSetting(k, null);
        var items = el.value.split(/[\n,]/).map(function(item) {
          return item.trim();
        }).filter(Boolean);
        saveSetting(k, items);
      };
    })(def.key, listInp));
    inputWrap.appendChild(listInp);
  } else {
    var textInp = document.createElement('input');
    textInp.type = 'text';
    textInp.className = 'settings-input';
    textInp.setAttribute('aria-label', ariaLabel);
    textInp.value = (value === null || value === undefined) ? '' : String(value);
    if (!value) textInp.placeholder = placeholderText;
    // Attach datalist for autocomplete suggestions (e.g., model list)
    if (def.suggestions && def.suggestions.length > 0) {
      var dlId = 'dl-' + def.key.replace(/\./g, '-');
      var dl = document.createElement('datalist');
      dl.id = dlId;
      for (var di = 0; di < def.suggestions.length; di++) {
        var dlOpt = document.createElement('option');
        dlOpt.value = def.suggestions[di];
        dl.appendChild(dlOpt);
      }
      textInp.setAttribute('list', dlId);
      inputWrap.appendChild(dl);
    }
    textInp.addEventListener('change', (function(k, el) {
      return function() { saveSetting(k, el.value === '' ? null : el.value); };
    })(def.key, textInp));
    inputWrap.appendChild(textInp);
  }

  var saved = document.createElement('span');
  saved.className = 'settings-saved-indicator';
  saved.textContent = '\u2713 ' + I18n.t('settings.saved');
  saved.setAttribute('data-key', def.key);
  saved.setAttribute('role', 'status');
  saved.setAttribute('aria-live', 'polite');
  inputWrap.appendChild(saved);

  row.appendChild(inputWrap);
  return row;
}

var RESTART_REQUIRED_KEYS = ['llm_backend', 'selected_model', 'ollama_base_url', 'openai_compatible_base_url',
  'bedrock_region', 'bedrock_cross_region', 'bedrock_profile', 'embeddings.enabled', 'embeddings.provider', 'embeddings.base_url', 'embeddings.model',
  'agent.auto_approve_tools', 'tunnel.provider', 'tunnel.netbird_custom_domain', 'tunnel.netbird_name_prefix',
  'tunnel.custom_command', 'tunnel.custom_health_url', 'tunnel.custom_url_pattern', 'tunnel.public_url',
  'gateway.rate_limit', 'gateway.max_connections'];

var _settingsSavedTimers = {};

function saveSetting(key, value) {
  var method = (value === null || value === undefined) ? 'DELETE' : 'PUT';
  var opts = { method: method };
  if (method === 'PUT') opts.body = { value: value };
  apiFetch('/api/settings/' + encodeURIComponent(key), opts).then(function() {
    var indicator = document.querySelector('.settings-saved-indicator[data-key="' + key + '"]');
    if (indicator) {
      if (_settingsSavedTimers[key]) clearTimeout(_settingsSavedTimers[key]);
      indicator.classList.add('visible');
      _settingsSavedTimers[key] = setTimeout(function() { indicator.classList.remove('visible'); }, 2000);
    }
    // Show restart banner for inference settings
    if (RESTART_REQUIRED_KEYS.indexOf(key) !== -1) {
      showRestartBanner();
    }
  }).catch(function(err) {
    showToast('Failed to save ' + key + ': ' + err.message, 'error');
  });
}

function showRestartBanner() {
  var container = document.querySelector('.settings-content');
  if (!container || container.querySelector('.restart-banner')) return;
  var banner = document.createElement('div');
  banner.className = 'restart-banner';
  banner.setAttribute('role', 'alert');
  var textSpan = document.createElement('span');
  textSpan.className = 'restart-banner-text';
  textSpan.textContent = '\u26A0\uFE0F ' + I18n.t('settings.restartRequired');
  banner.appendChild(textSpan);
  var restartBtn = document.createElement('button');
  restartBtn.className = 'restart-banner-btn';
  restartBtn.textContent = I18n.t('settings.restartNow');
  restartBtn.addEventListener('click', function() { triggerRestart(); });
  banner.appendChild(restartBtn);
  container.insertBefore(banner, container.firstChild);
}

function loadMcpServers() {
  var mcpList = document.getElementById('mcp-servers-list');
  mcpList.innerHTML = renderCardsSkeleton(2);

  Promise.all([
    apiFetch('/api/extensions').catch(function() { return { extensions: [] }; }),
    apiFetch('/api/extensions/registry').catch(function() { return { entries: [] }; }),
  ]).then(function(results) {
    var extData = results[0];
    var registryData = results[1];
    var mcpEntries = (registryData.entries || []).filter(function(e) { return e.kind === 'mcp_server'; });
    var installedMcp = (extData.extensions || []).filter(function(e) { return e.kind === 'mcp_server'; });

    mcpList.innerHTML = '';
    var renderedNames = {};

    // Registry entries (cross-referenced with installed)
    for (var i = 0; i < mcpEntries.length; i++) {
      renderedNames[mcpEntries[i].name] = true;
      var installedExt = installedMcp.find(function(e) { return e.name === mcpEntries[i].name; });
      mcpList.appendChild(renderMcpServerCard(mcpEntries[i], installedExt));
    }

    // Custom installed MCP servers not in registry
    for (var j = 0; j < installedMcp.length; j++) {
      if (!renderedNames[installedMcp[j].name]) {
        mcpList.appendChild(renderExtensionCard(installedMcp[j]));
      }
    }

    if (mcpList.children.length === 0) {
      mcpList.innerHTML = '<div class="empty-state">' + I18n.t('mcp.noServers') + '</div>';
    }
  }).catch(function(err) {
    mcpList.innerHTML = '<div class="empty-state">' + I18n.t('common.loadFailed') + ': '
      + escapeHtml(err.message) + '</div>';
  });
}

function loadChannelsStatus() {
  var container = document.getElementById('settings-channels-content');
  container.innerHTML = renderCardsSkeleton(6);

  Promise.all([
    apiFetch('/api/gateway/status').catch(function() { return {}; }),
    apiFetch('/api/extensions').catch(function() { return { extensions: [] }; }),
    apiFetch('/api/extensions/registry').catch(function() { return { entries: [] }; }),
  ]).then(function(results) {
    var status = results[0];
    var extensions = results[1].extensions || [];
    var registry = results[2].entries || [];

    container.innerHTML = '';

    // Built-in Channels section
    var builtinSection = document.createElement('div');
    builtinSection.className = 'extensions-section';
    var builtinTitle = document.createElement('h3');
    builtinTitle.textContent = I18n.t('channels.builtin');
    builtinSection.appendChild(builtinTitle);
    var builtinList = document.createElement('div');
    builtinList.className = 'extensions-list';

    builtinList.appendChild(renderBuiltinChannelCard(
      I18n.t('channels.webGateway'),
      I18n.t('channels.webGatewayDesc'),
      true,
      'SSE: ' + (status.sse_connections || 0) + ' \u00B7 WS: ' + (status.ws_connections || 0)
    ));

    var enabledChannels = status.enabled_channels || [];

    builtinList.appendChild(renderBuiltinChannelCard(
      I18n.t('channels.httpWebhook'),
      I18n.t('channels.httpWebhookDesc'),
      enabledChannels.indexOf('http') !== -1,
      I18n.t('channels.configureVia', { env: 'ENABLE_HTTP=true' })
    ));

    builtinList.appendChild(renderBuiltinChannelCard(
      I18n.t('channels.signal'),
      I18n.t('channels.signalDesc'),
      enabledChannels.indexOf('signal') !== -1,
      I18n.t('channels.configureVia', { env: 'SIGNAL_HTTP_URL, SIGNAL_ACCOUNT' })
    ));

    builtinList.appendChild(renderBuiltinChannelCard(
      I18n.t('channels.cli'),
      I18n.t('channels.cliDesc'),
      enabledChannels.indexOf('cli') !== -1,
      I18n.t('channels.runWith', { cmd: 'lunarwing run --cli' })
    ));

    builtinList.appendChild(renderBuiltinChannelCard(
      I18n.t('channels.repl'),
      I18n.t('channels.replDesc'),
      enabledChannels.indexOf('repl') !== -1,
      I18n.t('channels.runWith', { cmd: 'lunarwing run --repl' })
    ));

    builtinSection.appendChild(builtinList);
    container.appendChild(builtinSection);

    // Messaging Channels section — use extension cards with full stepper/pairing UI
    var channelEntries = registry.filter(function(e) {
      return e.kind === 'wasm_channel' || e.kind === 'channel';
    });
    var installedChannels = extensions.filter(function(e) {
      return e.kind === 'wasm_channel';
    });

    if (channelEntries.length > 0 || installedChannels.length > 0) {
      var messagingSection = document.createElement('div');
      messagingSection.className = 'extensions-section';
      var messagingTitle = document.createElement('h3');
      messagingTitle.textContent = I18n.t('channels.messaging');
      messagingSection.appendChild(messagingTitle);
      var messagingList = document.createElement('div');
      messagingList.className = 'extensions-list';

      var renderedNames = {};

      // Registry entries: show full ext card if installed, available card if not
      for (var i = 0; i < channelEntries.length; i++) {
        var entry = channelEntries[i];
        renderedNames[entry.name] = true;
        var installed = null;
        for (var k = 0; k < installedChannels.length; k++) {
          if (installedChannels[k].name === entry.name) { installed = installedChannels[k]; break; }
        }
        if (installed) {
          messagingList.appendChild(renderExtensionCard(installed));
        } else {
          messagingList.appendChild(renderAvailableExtensionCard(entry));
        }
      }

      // Installed channels not in registry (custom installs)
      for (var j = 0; j < installedChannels.length; j++) {
        if (!renderedNames[installedChannels[j].name]) {
          messagingList.appendChild(renderExtensionCard(installedChannels[j]));
        }
      }

      messagingSection.appendChild(messagingList);
      container.appendChild(messagingSection);
    }
  });
}

function renderBuiltinChannelCard(name, description, active, detail) {
  var card = document.createElement('div');
  card.className = 'ext-card ' + (active ? 'state-active' : 'state-inactive');

  var header = document.createElement('div');
  header.className = 'ext-header';

  var nameEl = document.createElement('span');
  nameEl.className = 'ext-name';
  nameEl.textContent = name;
  header.appendChild(nameEl);

  var kindEl = document.createElement('span');
  kindEl.className = 'ext-kind kind-builtin';
  kindEl.textContent = I18n.t('ext.builtin');
  header.appendChild(kindEl);

  var statusDot = document.createElement('span');
  statusDot.className = 'ext-auth-dot ' + (active ? 'authed' : 'unauthed');
  statusDot.title = active ? I18n.t('ext.active') : I18n.t('ext.inactive');
  header.appendChild(statusDot);

  card.appendChild(header);

  var desc = document.createElement('div');
  desc.className = 'ext-desc';
  desc.textContent = description;
  card.appendChild(desc);

  if (detail) {
    var detailEl = document.createElement('div');
    detailEl.className = 'ext-url';
    detailEl.textContent = detail;
    card.appendChild(detailEl);
  }

  var actions = document.createElement('div');
  actions.className = 'ext-actions';
  var label = document.createElement('span');
  label.className = 'ext-active-label';
  label.textContent = active ? I18n.t('ext.active') : I18n.t('ext.inactive');
  actions.appendChild(label);
  card.appendChild(actions);

  return card;
}

// --- Networking Settings ---

var NETWORKING_SETTINGS = [
  {
    group: 'cfg.group.tunnel',
    settings: [
      { key: 'tunnel.provider', label: 'cfg.tunnel_provider.label', description: 'cfg.tunnel_provider.desc',
        type: 'select', options: ['none', 'netbird', 'custom'] },
      { key: 'tunnel.netbird_custom_domain', label: 'cfg.tunnel_netbird_domain.label', description: 'cfg.tunnel_netbird_domain.desc', type: 'text' },
      { key: 'tunnel.netbird_name_prefix', label: 'cfg.tunnel_netbird_prefix.label', description: 'cfg.tunnel_netbird_prefix.desc', type: 'text' },
      { key: 'tunnel.custom_command', label: 'cfg.tunnel_custom_command.label', description: 'cfg.tunnel_custom_command.desc', type: 'text' },
      { key: 'tunnel.custom_health_url', label: 'cfg.tunnel_custom_health.label', description: 'cfg.tunnel_custom_health.desc', type: 'text' },
      { key: 'tunnel.custom_url_pattern', label: 'cfg.tunnel_custom_pattern.label', description: 'cfg.tunnel_custom_pattern.desc', type: 'text' },
      { key: 'tunnel.public_url', label: 'cfg.tunnel_public_url.label', description: 'cfg.tunnel_public_url.desc', type: 'text' },
    ]
  },
  {
    group: 'cfg.group.gateway',
    settings: [
      { key: 'gateway.rate_limit', label: 'cfg.gateway_rate_limit.label', description: 'cfg.gateway_rate_limit.desc', type: 'number', min: 0 },
      { key: 'gateway.max_connections', label: 'cfg.gateway_max_connections.label', description: 'cfg.gateway_max_connections.desc', type: 'number', min: 0 },
    ]
  },
];

function loadNetworkingSettings() {
  var container = document.getElementById('settings-networking-content');
  container.innerHTML = renderSettingsSkeleton(9);

  apiFetch('/api/settings/export').then(function(data) {
    var settings = data.settings || {};
    container.innerHTML = '';
    renderStructuredSettingsInto(container, NETWORKING_SETTINGS, settings, {});
  }).catch(function(err) {
    container.innerHTML = '<div class="empty-state">' + I18n.t('common.loadFailed') + ': '
      + escapeHtml(err.message) + '</div>';
  });
}

// --- Toasts ---

function showToast(message, type) {
  const container = document.getElementById('toasts');
  const toast = document.createElement('div');
  toast.className = 'toast toast-' + (type || 'info');
  // M13: the host is a polite live region; urgent errors assert themselves.
  toast.setAttribute('role', type === 'error' ? 'alert' : 'status');

  // Icon prefix
  const icon = document.createElement('span');
  icon.className = 'toast-icon';
  icon.setAttribute('aria-hidden', 'true');
  if (type === 'success') icon.textContent = '\u2713';
  else if (type === 'error') icon.textContent = '\u2717';
  else icon.textContent = '\u2139';
  toast.appendChild(icon);

  // Message text
  const text = document.createElement('span');
  text.textContent = message;
  toast.appendChild(text);

  // Countdown bar
  const countdown = document.createElement('div');
  countdown.className = 'toast-countdown';
  toast.appendChild(countdown);

  container.appendChild(toast);
  // Trigger slide-in
  requestAnimationFrame(() => toast.classList.add('visible'));
  setTimeout(() => {
    toast.classList.add('dismissing');
    toast.addEventListener('transitionend', () => toast.remove(), { once: true });
    // Fallback removal if transitionend doesn't fire
    setTimeout(() => { if (toast.parentNode) toast.remove(); }, 500);
  }, 4000);
}

// --- Welcome Card (Phase 4.2) ---

function showWelcomeCard() {
  const container = document.getElementById('chat-messages');
  if (!container || container.querySelector('.welcome-card')) return;
  const card = document.createElement('div');
  card.className = 'welcome-card';

  const heading = document.createElement('h2');
  heading.className = 'welcome-heading';
  heading.textContent = I18n.t('welcome.heading');
  card.appendChild(heading);

  const desc = document.createElement('p');
  desc.className = 'welcome-description';
  desc.textContent = I18n.t('welcome.description');
  card.appendChild(desc);

  const chips = document.createElement('div');
  chips.className = 'welcome-chips';

  const suggestions = [
    { key: 'welcome.runTool', fallback: 'Run a tool' },
    { key: 'welcome.checkJobs', fallback: 'Check job status' },
    { key: 'welcome.searchMemory', fallback: 'Search memory' },
    { key: 'welcome.manageRoutines', fallback: 'Manage routines' },
    { key: 'welcome.systemStatus', fallback: 'System status' },
    { key: 'welcome.writeCode', fallback: 'Write code' },
  ];
  suggestions.forEach(({ key, fallback }) => {
    const chip = document.createElement('button');
    chip.className = 'welcome-chip';
    chip.textContent = I18n.t(key) || fallback;
    chip.addEventListener('click', () => sendSuggestion(chip));
    chips.appendChild(chip);
  });

  card.appendChild(chips);
  container.appendChild(card);
}

function renderEmptyState({ icon, title, hint, action }) {
  const wrapper = document.createElement('div');
  wrapper.className = 'empty-state-card';

  if (icon) {
    const iconEl = document.createElement('div');
    iconEl.className = 'empty-state-icon';
    iconEl.textContent = icon;
    wrapper.appendChild(iconEl);
  }

  if (title) {
    const titleEl = document.createElement('div');
    titleEl.className = 'empty-state-title';
    titleEl.textContent = title;
    wrapper.appendChild(titleEl);
  }

  if (hint) {
    const hintEl = document.createElement('div');
    hintEl.className = 'empty-state-hint';
    hintEl.textContent = hint;
    wrapper.appendChild(hintEl);
  }

  if (action) {
    const btn = document.createElement('button');
    btn.className = 'empty-state-action';
    btn.textContent = action.label || 'Go';
    if (action.onClick) btn.addEventListener('click', action.onClick);
    wrapper.appendChild(btn);
  }

  return wrapper;
}

function sendSuggestion(btn) {
  const textarea = document.getElementById('chat-input');
  if (textarea) {
    textarea.value = btn.textContent;
    sendMessage();
  }
}

function removeWelcomeCard() {
  const card = document.querySelector('.welcome-card');
  if (card) card.remove();
}

// --- Connection Status Banner (Phase 4.1) ---

function showConnectionBanner(message, type) {
  const existing = document.getElementById('connection-banner');
  if (existing) existing.remove();

  const banner = document.createElement('div');
  banner.id = 'connection-banner';
  banner.className = 'connection-banner connection-banner-' + type;
  banner.textContent = message;
  document.body.appendChild(banner);
}

// --- Keyboard Shortcut Helpers (Phase 7.4) ---

function focusMemorySearch() {
  const memSearch = document.getElementById('memory-search');
  if (memSearch) {
    if (currentTab !== 'memory') switchTab('memory');
    memSearch.focus();
  }
}

function toggleShortcutsOverlay() {
  let overlay = document.getElementById('shortcuts-overlay');
  if (!overlay) {
    overlay = document.createElement('div');
    overlay.id = 'shortcuts-overlay';
    overlay.className = 'shortcuts-overlay';
    overlay.style.display = 'none';
    overlay.innerHTML =
      '<div class="shortcuts-content">'
      + '<h3>Keyboard Shortcuts</h3>'
      + '<div class="shortcut-row"><kbd>Ctrl/Cmd + 1-5</kbd> Switch tabs</div>'
      + '<div class="shortcut-row"><kbd>Ctrl/Cmd + N</kbd> New thread</div>'
      + '<div class="shortcut-row"><kbd>Ctrl/Cmd + K</kbd> Focus search/input</div>'
      + '<div class="shortcut-row"><kbd>Ctrl/Cmd + /</kbd> Toggle this overlay</div>'
      + '<div class="shortcut-row"><kbd>Escape</kbd> Close modals</div>'
      + '<button class="shortcuts-close">Close</button>'
      + '</div>';
    document.body.appendChild(overlay);
    overlay.querySelector('.shortcuts-close').addEventListener('click', () => {
      overlay.style.display = 'none';
    });
    overlay.addEventListener('click', (e) => {
      if (e.target === overlay) overlay.style.display = 'none';
    });
  }
  overlay.style.display = overlay.style.display === 'flex' ? 'none' : 'flex';
}

function closeModals() {
  // Close shortcuts overlay
  const shortcutsOverlay = document.getElementById('shortcuts-overlay');
  if (shortcutsOverlay) shortcutsOverlay.style.display = 'none';

  // Close restart confirmation modal
  const restartModal = document.getElementById('restart-confirm-modal');
  if (restartModal) restartModal.style.display = 'none';

  // M8: Escape also closes the restart progress loader. The watchdog is
  // kept running so a failed restart still surfaces the error state, and
  // a successful reconnect resets the restart state.
  hideRestartLoader(true);
}

// --- ARIA Accessibility (Phase 5.2) ---

function applyAriaAttributes() {
  const tabBar = document.querySelector('.tab-bar');
  if (tabBar) tabBar.setAttribute('role', 'tablist');

  document.querySelectorAll('.tab-bar button[data-tab]').forEach(btn => {
    const tab = btn.getAttribute('data-tab');
    const isActive = btn.classList.contains('active');
    btn.setAttribute('role', 'tab');
    btn.setAttribute('aria-selected', isActive ? 'true' : 'false');
    // L10: connect tabs to their panels and keep only the active tab in
    // the Tab sequence (roving tabindex)
    if (!btn.id) btn.id = 'tab-btn-' + tab;
    btn.setAttribute('aria-controls', 'tab-' + tab);
    btn.tabIndex = isActive ? 0 : -1;
  });

  document.querySelectorAll('.tab-panel').forEach(panel => {
    panel.setAttribute('role', 'tabpanel');
    panel.setAttribute('aria-hidden', panel.classList.contains('active') ? 'false' : 'true');
    const tab = panel.id.replace(/^tab-/, '');
    const btn = document.getElementById('tab-btn-' + tab);
    if (btn) panel.setAttribute('aria-labelledby', btn.id);
  });
}

// Apply ARIA attributes on initial load
applyAriaAttributes();

// L10: arrow-key tab navigation with roving tabindex; selection follows
// focus as keyboard and screen-reader users expect from a tablist.
document.querySelector('.tab-bar').addEventListener('keydown', (e) => {
  if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(e.key)) return;
  // Only consider visible tabs (mobile hides the Logs button)
  const tabs = Array.from(document.querySelectorAll('.tab-bar button[data-tab]'))
    .filter((b) => b.offsetParent !== null);
  const currentIndex = tabs.indexOf(document.activeElement);
  if (currentIndex < 0) return;
  e.preventDefault();
  let nextIndex;
  if (e.key === 'Home') nextIndex = 0;
  else if (e.key === 'End') nextIndex = tabs.length - 1;
  else nextIndex = (currentIndex + (e.key === 'ArrowRight' ? 1 : -1) + tabs.length) % tabs.length;
  const next = tabs[nextIndex];
  next.focus();
  switchTab(next.getAttribute('data-tab'));
});

// --- Utilities ---

function escapeHtml(str) {
  const div = document.createElement('div');
  div.textContent = str;
  return div.innerHTML;
}

// M9: escapeHtml() escapes & < > but not quotes, so it is not safe for
// values interpolated into quoted HTML attributes. Use this for those.
function escapeAttr(value) {
  return escapeHtml(value).replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}

function formatDate(isoString) {
  if (!isoString) return '-';
  const d = new Date(isoString);
  return d.toLocaleString();
}

// --- Event Listener Registration (CSP-safe, no inline handlers) ---

document.getElementById('auth-connect-btn').addEventListener('click', () => authenticate());
document.getElementById('restart-overlay').addEventListener('click', () => cancelRestart());
document.getElementById('restart-close-btn').addEventListener('click', () => cancelRestart());
document.getElementById('restart-cancel-btn').addEventListener('click', () => cancelRestart());
document.getElementById('restart-confirm-btn').addEventListener('click', () => confirmRestart());
document.getElementById('restart-btn').addEventListener('click', () => triggerRestart());
document.getElementById('restart-reload-btn').addEventListener('click', () => window.location.reload());
document.getElementById('restart-dismiss-btn').addEventListener('click', () => dismissRestartLoader());
document.getElementById('thread-new-btn').addEventListener('click', () => createNewThread());
document.getElementById('thread-toggle-btn').addEventListener('click', () => toggleThreadSidebar());
document.getElementById('assistant-thread').addEventListener('click', () => switchToAssistant());
document.getElementById('send-btn').addEventListener('click', () => sendMessage());
document.getElementById('cavepony-mode-select').addEventListener('change', (e) => saveCaveponyMode(e.target.value));
document.getElementById('memory-edit-btn').addEventListener('click', () => startMemoryEdit());
document.getElementById('memory-save-btn').addEventListener('click', () => saveMemoryEdit());
document.getElementById('memory-cancel-btn').addEventListener('click', () => cancelMemoryEdit());
document.getElementById('logs-server-level').addEventListener('change', (e) => setServerLogLevel(e.target.value));
document.getElementById('logs-pause-btn').addEventListener('click', () => toggleLogsPause());
document.getElementById('logs-clear-btn').addEventListener('click', () => clearLogs());
document.getElementById('wasm-install-btn').addEventListener('click', () => installWasmExtension());
document.getElementById('mcp-add-btn').addEventListener('click', () => addMcpServer());
document.getElementById('mcp-install-placement').addEventListener('change', function(event) {
  setMcpInstallPlacement(event.target.value);
});
document.querySelectorAll('.mcp-transport-option').forEach(function(button) {
  button.addEventListener('click', function() {
    setMcpInstallTransport(button.dataset.mcpTransport);
  });
});
document.getElementById('skill-search-btn').addEventListener('click', () => searchClawHub());
document.getElementById('skill-install-btn').addEventListener('click', () => installSkillFromForm());
document.getElementById('settings-export-btn').addEventListener('click', () => exportSettings());
document.getElementById('settings-import-btn').addEventListener('click', () => importSettings());
document.getElementById('settings-back-btn')?.addEventListener('click', () => settingsBack());

// --- Mobile: close thread sidebar on outside click ---
document.addEventListener('click', function(e) {
  const sidebar = document.getElementById('thread-sidebar');
  if (sidebar && sidebar.classList.contains('expanded-mobile') &&
      !sidebar.contains(e.target)) {
    sidebar.classList.remove('expanded-mobile');
    document.getElementById('thread-toggle-btn').innerHTML = '&raquo;';
  }
});

// --- Delegated Event Handlers (for dynamically generated HTML) ---

document.addEventListener('click', function(e) {
  const el = e.target.closest('[data-action]');
  if (!el) return;
  const action = el.dataset.action;

  switch (action) {
    case 'copy-code':
      copyCodeBlock(el);
      break;
    case 'breadcrumb-root':
      e.preventDefault();
      loadMemoryTree();
      break;
    case 'breadcrumb-file':
      e.preventDefault();
      readMemoryFile(el.dataset.path);
      break;
    case 'cancel-job':
      e.stopPropagation();
      cancelJob(el.dataset.id);
      break;
    case 'open-job':
      openJobDetail(el.dataset.id);
      break;
    case 'close-job-detail':
      closeJobDetail();
      break;
    case 'restart-job':
      restartJob(el.dataset.id);
      break;
    case 'open-routine':
      openRoutineDetail(el.dataset.id);
      break;
    case 'toggle-routine':
      e.stopPropagation();
      toggleRoutine(el.dataset.id);
      break;
    case 'trigger-routine':
      e.stopPropagation();
      triggerRoutine(el.dataset.id);
      break;
    case 'delete-routine':
      e.stopPropagation();
      deleteRoutine(el.dataset.id, el.dataset.name);
      break;
    case 'close-routine-detail':
      closeRoutineDetail();
      break;
    case 'open-mission':
      openMissionDetail(el.dataset.id);
      break;
    case 'close-mission-detail':
      closeMissionDetail();
      break;
    case 'view-run-job':
      e.preventDefault();
      switchTab('jobs');
      openJobDetail(el.dataset.id);
      break;
    case 'copy-tee-report':
      copyTeeReport();
      break;
    case 'switch-language':
      if (typeof switchLanguage === 'function') switchLanguage(el.dataset.lang);
      break;
  }
});

document.getElementById('language-btn').addEventListener('click', function() {
  if (typeof toggleLanguageMenu === 'function') toggleLanguageMenu();
});

// --- H2: mobile "More" overflow menu (Logs, theme, language) ---
(function setupMoreMenu() {
  const moreBtn = document.getElementById('more-btn');
  const moreMenu = document.getElementById('more-menu');
  if (!moreBtn || !moreMenu) return;
  const setOpen = (open) => {
    moreMenu.style.display = open ? 'flex' : 'none';
    moreBtn.setAttribute('aria-expanded', String(open));
  };
  moreBtn.addEventListener('click', (e) => {
    e.stopPropagation();
    setOpen(moreMenu.style.display !== 'flex');
  });
  document.addEventListener('click', (e) => {
    if (moreMenu.style.display !== 'flex') return;
    if (!moreMenu.contains(e.target) && !moreBtn.contains(e.target)) setOpen(false);
  });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') setOpen(false);
  });
  document.getElementById('more-logs-btn').addEventListener('click', () => {
    setOpen(false);
    switchTab('logs');
  });
  document.getElementById('more-theme-btn').addEventListener('click', () => {
    toggleTheme();
  });
})();

// --- Confirmation Modal ---

var _confirmModalCallback = null;

function showConfirmModal(title, message, onConfirm, confirmLabel, confirmClass) {
  var modal = document.getElementById('confirm-modal');
  document.getElementById('confirm-modal-title').textContent = title;
  document.getElementById('confirm-modal-message').textContent = message || '';
  document.getElementById('confirm-modal-message').style.display = message ? '' : 'none';
  var btn = document.getElementById('confirm-modal-btn');
  btn.textContent = confirmLabel || I18n.t('btn.confirm');
  btn.className = confirmClass || 'btn-danger';
  _confirmModalCallback = onConfirm;
  modal.style.display = 'flex';
  btn.focus();
}

function closeConfirmModal() {
  document.getElementById('confirm-modal').style.display = 'none';
  _confirmModalCallback = null;
}

document.getElementById('confirm-modal-btn').addEventListener('click', function() {
  if (_confirmModalCallback) _confirmModalCallback();
  closeConfirmModal();
});
document.getElementById('confirm-modal-cancel-btn').addEventListener('click', closeConfirmModal);
document.getElementById('confirm-modal').addEventListener('click', function(e) {
  if (e.target === this) closeConfirmModal();
});

// --- Generic Prompt Modal (L9: replaces blocking window.prompt) ---

var _promptModalCallback = null;

// fields: [{ key, label, value? }]. onSubmit receives { key: trimmedValue }.
// The modal stays open until every field is non-empty.
function showPromptModal(title, fields, onSubmit) {
  var modal = document.getElementById('prompt-modal');
  document.getElementById('prompt-modal-title').textContent = title;
  var container = document.getElementById('prompt-modal-fields');
  container.innerHTML = '';
  fields.forEach(function(f) {
    var label = document.createElement('label');
    label.className = 'prompt-modal-field';
    var caption = document.createElement('span');
    caption.textContent = f.label;
    var input = document.createElement('input');
    input.type = 'text';
    input.id = 'prompt-modal-field-' + f.key;
    input.value = f.value || '';
    label.appendChild(caption);
    label.appendChild(input);
    container.appendChild(label);
  });
  _promptModalCallback = function() {
    var values = {};
    for (var i = 0; i < fields.length; i++) {
      var v = document.getElementById('prompt-modal-field-' + fields[i].key).value.trim();
      if (v === '') return false;
      values[fields[i].key] = v;
    }
    onSubmit(values);
    return true;
  };
  modal.style.display = 'flex';
  var first = container.querySelector('input');
  if (first) first.focus();
}

function closePromptModal() {
  document.getElementById('prompt-modal').style.display = 'none';
  _promptModalCallback = null;
}

document.getElementById('prompt-modal-btn').addEventListener('click', function() {
  if (_promptModalCallback && _promptModalCallback() === false) return;
  closePromptModal();
});
document.getElementById('prompt-modal-cancel-btn').addEventListener('click', closePromptModal);
document.getElementById('prompt-modal').addEventListener('click', function(e) {
  if (e.target === this) closePromptModal();
});
document.getElementById('prompt-modal-fields').addEventListener('keydown', function(e) {
  if (e.key === 'Enter') {
    e.preventDefault();
    document.getElementById('prompt-modal-btn').click();
  }
});
document.addEventListener('keydown', function(e) {
  if (e.key === 'Escape' && document.getElementById('confirm-modal').style.display === 'flex') {
    closeConfirmModal();
  }
  if (e.key === 'Escape' && document.getElementById('prompt-modal').style.display === 'flex') {
    closePromptModal();
  }
});

// --- Settings Import/Export ---

function exportSettings() {
  apiFetch('/api/settings/export').then(function(data) {
    var blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
    var url = URL.createObjectURL(blob);
    var a = document.createElement('a');
    a.href = url;
    a.download = 'lunarwing-settings.json';
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    URL.revokeObjectURL(url);
    showToast(I18n.t('settings.exportSuccess'), 'success');
  }).catch(function(err) {
    showToast(I18n.t('settings.exportFailed', { message: err.message }), 'error');
  });
}

function importSettings() {
  var input = document.createElement('input');
  input.type = 'file';
  input.accept = '.json,application/json';
  input.addEventListener('change', function() {
    if (!input.files || !input.files[0]) return;
    var reader = new FileReader();
    reader.onload = function() {
      try {
        var data = JSON.parse(reader.result);
        apiFetch('/api/settings/import', {
          method: 'POST',
          body: data,
        }).then(function() {
          showToast(I18n.t('settings.importSuccess'), 'success');
          loadSettingsSubtab(currentSettingsSubtab);
        }).catch(function(err) {
          showToast(I18n.t('settings.importFailed', { message: err.message }), 'error');
        });
      } catch (e) {
        showToast(I18n.t('settings.importFailed', { message: e.message }), 'error');
      }
    };
    reader.readAsText(input.files[0]);
  });
  input.click();
}

// --- Settings Search ---

document.getElementById('settings-search-input').addEventListener('input', function() {
  var query = this.value.toLowerCase();
  var activePanel = document.querySelector('.settings-subpanel.active');
  if (!activePanel) return;
  var rows = activePanel.querySelectorAll('.settings-row');
  if (rows.length === 0) return;
  var visibleCount = 0;
  rows.forEach(function(row) {
    var text = row.textContent.toLowerCase();
    if (query === '' || text.indexOf(query) !== -1) {
      row.classList.remove('search-hidden');
      if (!row.classList.contains('hidden')) visibleCount++;
    } else {
      row.classList.add('search-hidden');
    }
  });
  // Show/hide group titles based on visible children
  var groups = activePanel.querySelectorAll('.settings-group');
  groups.forEach(function(group) {
    var visibleRows = group.querySelectorAll('.settings-row:not(.search-hidden):not(.hidden)');
    if (visibleRows.length === 0 && query !== '') {
      group.style.display = 'none';
    } else {
      group.style.display = '';
    }
  });
  // Show/hide empty state
  var existingEmpty = activePanel.querySelector('.settings-search-empty');
  if (existingEmpty) existingEmpty.remove();
  if (query !== '' && visibleCount === 0) {
    var empty = document.createElement('div');
    empty.className = 'settings-search-empty';
    empty.textContent = I18n.t('settings.noMatchingSettings', { query: this.value });
    activePanel.appendChild(empty);
  }
});
