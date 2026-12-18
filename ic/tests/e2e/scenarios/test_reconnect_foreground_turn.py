"""Foreground-turn survival across a history reload (WI#1216).

A mission notice is an independent event (WI#1210): it can trail a question that
is still running. These scenarios drive the real `loadHistory` and the real SSE
handlers with a stub transport, so a trailing notice must neither discard the
live work of a pending question nor revive progress of a turn that has ended.
"""

import pytest


PENDING_STATES = ["Processing", "Retrying"]


def _question(state="Processing", **overrides):
    turn = {
        "turn_number": 0,
        "user_input": "the question",
        "response": None,
        "state": state,
        "started_at": "2026-12-18T10:00:00Z",
        "completed_at": None,
        "tool_calls": [],
    }
    turn.update(overrides)
    return turn


def _notice(number):
    return {
        "turn_number": number,
        "user_input": "",
        "response": f"notice {number}",
        "state": "Completed",
        "started_at": "2026-12-18T10:00:05Z",
        "completed_at": "2026-12-18T10:00:05Z",
        "tool_calls": [],
    }


def _page(turns, has_more=False):
    return {"turns": turns, "has_more": has_more}


@pytest.fixture
async def gateway_page(page):
    """A page whose EventSource is a controllable fake.

    app.js constructs `new EventSource(...)` and binds named listeners; the fake
    records them and exposes `window.__sseTarget.dispatch(type, payload)` so the
    scenarios drive the exact SSE contract without a live stream.
    """
    await page.add_init_script(
        """
        class FakeEventSource {
          constructor(url) { this.url = url; this._listeners = {}; window.__sseTarget = this; }
          addEventListener(type, fn) { (this._listeners[type] = this._listeners[type] || []).push(fn); }
          removeEventListener(type, fn) {
            const arr = this._listeners[type] || [];
            const i = arr.indexOf(fn);
            if (i >= 0) arr.splice(i, 1);
          }
          dispatch(type, dataObj) {
            const evt = new MessageEvent(type, { data: JSON.stringify(dataObj) });
            (this._listeners[type] || []).forEach((fn) => fn(evt));
          }
          close() { /* no-op */ }
        }
        window.EventSource = FakeEventSource;
        """
    )
    await page.reload()
    await page.wait_for_selector("#auth-screen", state="hidden", timeout=15000)
    return page


# One page-side driver for every scenario. `spec` carries the queued pages, the
# events to fire, and what to stream first; the snapshots it returns are asserted
# in Python, so no scenario data is interpolated into the evaluated source.
_DRIVER = """
async (spec) => {
  const container = document.getElementById('chat-messages');
  const realFetch = window.fetch;
  window.__pages = spec.pages.map((p) => p.body);
  window.__heldOnce = false;
  window.__releasePage = null;
  window.fetch = (url, opts) => {
    const u = String(url);
    if (!u.includes('/api/chat/history')) return realFetch(url, opts);
    const next = window.__pages.shift();
    if (!next) return Promise.reject(new Error('no queued history page'));
    const answer = () => Promise.resolve({
      ok: true, status: 200, json: () => Promise.resolve(next),
    });
    // Only the first page is held: the page a stale response is replaced with
    // answers immediately.
    if (!spec.hold || window.__heldOnce) return answer();
    window.__heldOnce = true;
    return new Promise((resolve) => { window.__releasePage = () => resolve(answer()); });
  };

  const settle = (ms) => new Promise((r) => setTimeout(r, ms));
  const read = () => ({
    live: container.querySelector('.activity-live-work-output')?.textContent || null,
    streaming: !!container.querySelector('.activity-live-work[data-streaming="true"]'),
    thinking: container.querySelector('.activity-thinking-text')?.textContent || null,
    assistants: [...container.querySelectorAll('.message.assistant .message-content')].map((e) => e.textContent),
    users: [...container.querySelectorAll('.message.user .message-content')].map((e) => e.textContent),
    snapshotKept: _streamSnapshots.has('T1'),
  });
  const fire = (events) => {
    for (const ev of events || []) window.__sseTarget.dispatch(ev.type, ev.data);
  };

  finalizeActivityGroup();
  resetStreamingState();
  _streamSnapshots.clear();
  _foregroundQuestionByThread.clear();
  _liveEpochByThread.clear();
  _pendingClientTurnByThread.clear();
  _pageSettledReply = null;
  _historyStaleRetries = 0;
  container.replaceChildren();
  currentThreadId = 'T1';

  if (spec.stream) {
    getOrCreateStreamingMessage('T1');
    _streamBuffer = 'rendered ';
    flushStreamBuffer();
    _streamBuffer = 'suffix';
  }
  if (spec.pendingTurnId) _pendingClientTurnByThread.set('T1', spec.pendingTurnId);

  // A page that is already on screen before the scenario's own load.
  if (spec.preload) {
    window.__pages = [spec.preload];
    loadHistory();
    await settle(20);
    window.__pages = spec.pages.map((p) => p.body);
  }

  fire(spec.beforeLoad);
  loadHistory(spec.cursor ? spec.cursor.before : undefined, spec.cursor ? spec.cursor.id : undefined);
  fire(spec.duringLoad);
  if (spec.switchTo) currentThreadId = spec.switchTo;
  await settle(15);

  const mid = read();
  if (window.__releasePage) { window.__releasePage(); window.__releasePage = null; }
  await settle(25);
  await settle(25);
  return { mid, end: read() };
}
"""


@pytest.mark.parametrize("state", PENDING_STATES)
@pytest.mark.parametrize("notices", [1, 3])
async def test_trailing_notices_keep_pending_live_work(gateway_page, state, notices):
    """A pending question keeps its live work across a reload with notices after it."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "pages": [{"body": _page([_question(state)] + [_notice(n) for n in range(1, notices + 1)])}],
        },
    )

    assert result["end"]["live"] == "rendered suffix"
    assert result["end"]["streaming"] is True
    assert result["end"]["thinking"] is None
    assert result["end"]["assistants"] == [f"notice {n}" for n in range(1, notices + 1)]
    assert result["end"]["users"] == ["the question"]


@pytest.mark.parametrize("state", PENDING_STATES)
async def test_trailing_notice_shows_indicator_without_a_stream(gateway_page, state):
    """With no live text the pending question still gets its progress indicator."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {"pages": [{"body": _page([_question(state), _notice(1)])}]},
    )

    assert result["end"]["live"] is None
    assert result["end"]["thinking"] is not None
    assert result["end"]["assistants"] == ["notice 1"]


@pytest.mark.parametrize("state", ["Completed", "Failed", "Interrupted"])
async def test_terminal_foreground_turn_is_not_revived(gateway_page, state):
    """A completed, failed or interrupted turn must not revive stale progress."""
    answered = state == "Completed"
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "pages": [
                {
                    "body": _page(
                        [
                            _question(
                                state,
                                response="the answer" if answered else None,
                                completed_at="2026-12-18T10:02:00Z" if answered else None,
                            ),
                            _notice(1),
                        ]
                    )
                }
            ],
        },
    )

    assert result["end"]["live"] is None
    assert result["end"]["thinking"] is None
    if answered:
        assert "the answer" in result["end"]["assistants"]


async def test_later_terminal_turn_beats_an_earlier_pending_one(gateway_page):
    """An earlier pending question never wins over a newer terminal one."""
    later = {
        "turn_number": 1,
        "user_input": "a later question",
        "response": "final answer",
        "state": "Completed",
        "started_at": "2026-12-18T10:01:00Z",
        "completed_at": "2026-12-18T10:01:00Z",
        "tool_calls": [],
    }
    result = await gateway_page.evaluate(
        _DRIVER,
        {"stream": True, "pages": [{"body": _page([_question("Processing"), later, _notice(2)])}]},
    )

    assert result["end"]["live"] is None
    assert result["end"]["thinking"] is None
    assert "final answer" in result["end"]["assistants"]


async def test_notices_only_page_keeps_the_snapshot_for_an_older_page(gateway_page):
    """A first page with no question cannot settle the foreground state."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "pages": [{"body": _page([_notice(1), _notice(2)], has_more=True)}],
        },
    )

    assert result["end"]["live"] is None
    assert result["end"]["thinking"] is None
    assert result["end"]["snapshotKept"] is True


async def test_older_page_revealing_the_question_restores_progress(gateway_page):
    """Once an older page shows the pending question, progress returns."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "preload": _page([_notice(1), _notice(2)], has_more=True),
            "cursor": {"before": "2026-12-18T10:00:00Z", "id": "cursor-id"},
            "pages": [{"body": _page([_question("Processing")])}],
        },
    )

    assert result["end"]["live"] == "rendered suffix"


async def test_notices_only_page_with_no_older_rows_drops_the_snapshot(gateway_page):
    """With no older rows the thread has no foreground turn, so the stash is stale."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {"stream": True, "pages": [{"body": _page([_notice(1)], has_more=False)}]},
    )

    assert result["end"]["snapshotKept"] is False
    assert result["end"]["live"] is None
    assert result["end"]["thinking"] is None


async def test_older_page_cannot_revive_a_settled_question(gateway_page):
    """An older page holding a superseded marker never overrides a settled one."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "preload": _page(
                [_question("Completed", response="final answer", completed_at="2026-12-18T10:02:00Z")],
                has_more=True,
            ),
            "cursor": {"before": "2026-12-18T10:00:00Z", "id": "cursor-id"},
            "pages": [{"body": _page([_question("Processing")])}],
        },
    )

    assert result["end"]["live"] is None
    assert result["end"]["thinking"] is None
    assert "final answer" in result["end"]["assistants"]


async def test_page_landing_after_the_live_answer_neither_erases_nor_doubles_it(gateway_page):
    """A page fetched before the reply must not overwrite the answer that arrived."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "hold": True,
            "pages": [
                {"body": _page([_question("Processing"), _notice(1)])},
                {"body": _page([_question("Completed", response="the answer"), _notice(1)])},
            ],
            "duringLoad": [
                {"type": "status", "data": {"thread_id": "T1", "message": "Done"}},
                {
                    "type": "response",
                    "data": {
                        "thread_id": "T1",
                        "content": "the answer",
                        "message_id": "m1",
                        "client_turn_id": "t1",
                    },
                },
            ],
        },
    )

    assert result["mid"]["assistants"] == ["the answer"]
    assert result["end"]["assistants"].count("the answer") == 1
    assert "notice 1" in result["end"]["assistants"]
    assert result["end"]["live"] is None
    assert result["end"]["thinking"] is None


async def test_page_already_carrying_the_answer_does_not_double_the_live_reply(gateway_page):
    """The reply is written to history before it is delivered, so it renders once."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "pendingTurnId": "t1",
            "pages": [{"body": _page([_question("Completed", response="the answer"), _notice(1)])}],
        },
    )

    assert result["end"]["assistants"].count("the answer") == 1
    assert result["end"]["assistants"].count("notice 1") == 1


async def test_uncorrelated_notice_does_not_end_the_foreground_turn(gateway_page):
    """A notice carries no message_id: it ends no turn and leaves live work alone."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "hold": True,
            "pages": [{"body": _page([_question("Processing"), _notice(1)])}],
            "duringLoad": [
                {"type": "response", "data": {"thread_id": "T1", "content": "mission notice"}},
            ],
        },
    )

    # While the page is held: the notice is shown and the live work is untouched.
    assert result["mid"]["live"] == "rendered "
    assert result["mid"]["streaming"] is True
    assert "mission notice" in result["mid"]["assistants"]

    # Once the page lands its own notice row is authoritative, and the pending
    # question still restores its full live text.
    assert result["end"]["live"] == "rendered suffix"
    assert result["end"]["assistants"].count("notice 1") == 1


async def test_correlated_reply_still_ends_the_foreground_turn(gateway_page):
    """A reply correlated to a user message is the answer and finishes the turn."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "pages": [{"body": _page([_question("Processing")])}],
            "duringLoad": [
                {
                    "type": "response",
                    "data": {"thread_id": "T1", "content": "real answer", "message_id": "m1"},
                },
            ],
        },
    )

    assert result["mid"]["streaming"] is False
    assert "real answer" in result["mid"]["assistants"]


async def test_rejection_does_not_revive_progress(gateway_page):
    """A rejected turn ends without a reply and must not be revived by a reload."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "pages": [{"body": _page([_question("Failed"), _notice(1)])}],
            "beforeLoad": [{"type": "status", "data": {"thread_id": "T1", "message": "Rejected"}}],
        },
    )

    assert result["end"]["live"] is None
    assert result["end"]["thinking"] is None


async def test_another_conversation_survives_a_stale_response(gateway_page):
    """A page for a thread the user left must not render, and its stream survives."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "hold": True,
            "switchTo": "T2",
            "pages": [{"body": _page([_question("Processing"), _notice(1)])}],
        },
    )

    assert "notice 1" not in result["end"]["assistants"]
    assert result["end"]["live"] == "rendered "
