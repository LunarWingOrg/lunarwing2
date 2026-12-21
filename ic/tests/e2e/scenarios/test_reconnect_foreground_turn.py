"""Foreground-turn survival across a history reload (WI#1216).

A mission notice is an independent event (WI#1210): it can trail a question that
is still running. These scenarios drive the real `loadHistory` and the real SSE
handlers with a stub transport, so a trailing notice must neither discard the
live work of a pending question nor revive progress of a turn that has ended.
"""

import json
import mimetypes
from pathlib import Path
from urllib.parse import urlparse

import pytest
from playwright.async_api import async_playwright


PENDING_STATES = ["Processing", "Retrying"]
STATIC = Path(__file__).resolve().parents[3] / "src/channels/web/static"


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


def _notice(number, **overrides):
    turn = {
        "turn_number": number,
        "user_input": "",
        "response": f"notice {number}",
        "state": "Completed",
        "started_at": "2026-12-18T10:00:05Z",
        "completed_at": "2026-12-18T10:00:05Z",
        "tool_calls": [],
    }
    turn.update(overrides)
    return turn


def _page(turns, has_more=False):
    return {"turns": turns, "has_more": has_more}


def _notice_page(notices):
    return {
        **_page(notices, has_more=True),
        "oldest_timestamp": notices[0]["started_at"],
        "oldest_message_id": notices[0]["notice_id"],
    }


@pytest.fixture(scope="session")
async def reconnect_browser():
    async with async_playwright() as playwright:
        browser = await playwright.chromium.launch()
        yield browser
        await browser.close()


@pytest.fixture
async def gateway_page(reconnect_browser):
    """A page whose EventSource is a controllable fake.

    app.js constructs `new EventSource(...)` and binds named listeners; the fake
    records them and exposes `window.__sseTarget.dispatch(type, payload)` so the
    scenarios drive the exact SSE contract without a live stream.
    """
    context = await reconnect_browser.new_context(viewport={"width": 1280, "height": 720})
    page = await context.new_page()
    errors = []
    page.on("pageerror", lambda error: errors.append(str(error)))

    async def route_request(route):
        path = urlparse(route.request.url).path
        if not path.startswith("/api/"):
            asset = STATIC / (path.lstrip("/") or "index.html")
            if asset.is_file() and asset.resolve().is_relative_to(STATIC):
                await route.fulfill(path=asset, content_type=mimetypes.guess_type(str(asset))[0])
            else:
                await route.fulfill(status=404, body="Not found")
            return
        data = {}
        if path == "/api/chat/threads":
            data = {"threads": []}
        elif path == "/api/chat/pending-gates":
            data = {"gates": []}
        elif path == "/api/settings":
            data = {"settings": {}}
        await route.fulfill(json=data)

    await page.route("http://reconnect.test/**", route_request)
    await page.add_init_script(
        """
        class FakeEventSource {
          constructor(url) {
            this.url = url;
            this._listeners = {};
            if (url.includes('/api/chat/events')) window.__sseTarget = this;
          }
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
    await page.goto("http://reconnect.test/")
    await page.locator("#token-input").fill("reconnect-test-token")
    await page.locator("#auth-connect-btn").click()
    await page.wait_for_selector("#auth-screen", state="hidden", timeout=15000)
    yield page
    await context.close()
    assert not errors, errors


# One page-side driver for every scenario. `spec` carries the queued pages, the
# events to fire, and what to stream first; the snapshots it returns are asserted
# in Python, so no scenario data is interpolated into the evaluated source.
_DRIVER = """
async (spec) => {
  const container = document.getElementById('chat-messages');
  const realFetch = window.fetch;
  const sending = spec.send !== undefined && spec.send !== null;
  const cursors = [];
  let sentBody = null;
  window.__pages = spec.pages.map((p) => p.body);
  window.__heldOnce = false;
  window.__releasePage = null;
  window.fetch = (url, opts) => {
    const u = String(url);
    if (u.includes('/api/chat/send')) {
      sentBody = JSON.parse(opts.body);
      return Promise.resolve({
        ok: true, status: 202,
        json: () => Promise.resolve({ message_id: 'sent-message', status: 'accepted' }),
      });
    }
    if (!u.includes('/api/chat/history')) return realFetch(url, opts);
    const params = new URL(u, location.href).searchParams;
    cursors.push([params.get('before'), params.get('before_id')]);
    const next = window.__pages.shift();
    if (!next) return Promise.reject(new Error('no queued history page'));
    const answer = () => Promise.resolve({
      ok: true, status: 200, json: () => Promise.resolve(next),
    });
    // Only the first page is held: the page a stale response is replaced with
    // answers immediately.
    if (!spec.hold || window.__heldOnce || window.__preloading) return answer();
    window.__heldOnce = true;
    return new Promise((resolve) => { window.__releasePage = () => resolve(answer()); });
  };

  const settle = (ms) => new Promise((r) => setTimeout(r, ms));
  const read = () => ({
    live: container.querySelector('.activity-live-work-output')?.textContent || null,
    streaming: !!container.querySelector('.activity-live-work[data-streaming="true"]'),
    thinking: container.querySelector('.activity-thinking-text')?.textContent || null,
    assistants: [...container.querySelectorAll('.message.assistant .message-content')].map((e) => e.textContent.trim()),
    users: [...container.querySelectorAll('.message.user .message-content')].map((e) => e.textContent),
    tools: [...container.querySelectorAll('.tool-call-name')].map((e) => e.textContent),
    snapshotKept: _streamSnapshots.has('T1'),
    responseRendered: didRenderResponse('T1'),
    liveNoticeCounts: Object.fromEntries([..._liveNoticesByThread].map(([id, rows]) => [id, rows.length])),
    unread: Object.fromEntries(unreadThreads),
  });
  const fire = (events) => {
    for (const ev of events || []) {
      const data = { ...ev.data };
      if (data.client_turn_id === '$sent') data.client_turn_id = sentBody.client_turn_id;
      window.__sseTarget.dispatch(ev.type, data);
    }
  };

  finalizeActivityGroup();
  resetStreamingState();
  _streamSnapshots.clear();
  _foregroundQuestionByThread.clear();
  _historyCursorOrigin = null;
  _liveEpochByThread.clear();
  _pendingClientTurnByThread.clear();
  _liveNoticesByThread.clear();
  _historyNoticeKeysByThread.clear();
  unreadThreads.clear();
  _responseRenderedAt.clear();
  _pageSettledReply = null;
  container.replaceChildren();
  currentThreadId = 'T1';

  const startStream = () => {
    getOrCreateStreamingMessage('T1');
    _streamBuffer = 'rendered ';
    flushStreamBuffer();
    _streamBuffer = 'suffix';
  };
  if (spec.stream && !sending) startStream();

  // A page that is already on screen before the scenario's own load.
  if (spec.preload) {
    window.__preloading = true;
    window.__pages = [spec.preload];
    loadHistory();
    await settle(20);
    window.__preloading = false;
    window.__pages = spec.pages.map((p) => p.body);
  }

  if (sending) {
    document.getElementById('chat-input').value = spec.send;
    if (spec.image) {
      const data = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=';
      stagedImages = [{ media_type: 'image/png', data, dataUrl: 'data:image/png;base64,' + data }];
    }
    const sentAt = Date.now();
    sendMessage();
    // The browser and server clocks need not agree.
    for (const body of [...window.__pages, ...(spec.refresh || [])]) {
      for (const turn of body.turns) {
        if (turn.started_at === '$sent') {
          turn.started_at = new Date(sentAt + (spec.serverOffset ?? 100)).toISOString();
        }
      }
    }
    if (spec.stream) startStream();
  }
  fire(spec.beforeLoad);
  const scrollUp = () => {
    container.scrollTop = 0;
    container.dispatchEvent(new Event('scroll'));
  };
  if (spec.scroll) scrollUp();
  else loadHistory(spec.cursor ? spec.cursor.before : undefined, spec.cursor ? spec.cursor.id : undefined);
  fire(spec.duringLoad);
  if (spec.switchTo) currentThreadId = spec.switchTo;
  await settle(15);

  const mid = read();
  if (window.__releasePage) { window.__releasePage(); window.__releasePage = null; }
  await settle(25);
  await settle(25);
  if (spec.scroll) {
    for (let i = 1; i < spec.pages.length; i++) {
      scrollUp();
      await settle(25);
    }
  }
  const loaded = read();
  fire(spec.afterLoad);
  await settle(spec.waitAfter || 20);
  const refreshed = [];
  for (const body of spec.refresh || []) {
    window.__pages = [body];
    loadHistory();
    await settle(25);
    refreshed.push(read());
  }
  const end = read();
  const visited = [];
  for (const visit of spec.visit || []) {
    window.__pages = [visit.body];
    switchThread(visit.threadId);
    await settle(25);
    fire(visit.afterLoad);
    visited.push(read());
  }
  window.fetch = realFetch;
  return { mid, loaded, end, refreshed, visited, cursors };
}
"""


@pytest.mark.parametrize("older_page", [False, True])
async def test_unsupported_call_prose_keeps_the_final_answer(gateway_page, older_page):
    turns = [
        _question("Completed", preamble="going to check", response="final"),
        _question("Completed", user_input="second", tool_calls=[{"name": "read"}],
                  after_tools="after reading", response="done"),
    ]
    spec = {"pages": [{"body": _page(turns)}]}
    if older_page:
        spec["preload"] = _page([_notice(1)], has_more=True)
        spec["cursor"] = {"before": "2026-12-18T10:00:05Z", "id": "cursor-id"}
    result = await gateway_page.evaluate(_DRIVER, spec)
    assert result["end"]["users"] == ["the question", "second"]
    items = gateway_page.locator("#chat-messages :is(.message.assistant .message-content, .tool-call-name)")
    assert [s.strip() for s in await items.all_text_contents()] == [
        "going to check", "final", "✓ read", "after reading", "done",
    ] + (["notice 1"] if older_page else [])


@pytest.mark.parametrize("older_page", [False, True])
async def test_imported_tool_history_preserves_order_and_missing_output(gateway_page, older_page):
    fixture = Path(__file__).resolve().parents[2] / "fixtures/kawarimi_tool_history.json"
    turn = _question(**json.loads(fixture.read_text())["turn"])
    spec = {"pages": [{"body": _page([turn])}]}
    if older_page:
        spec["preload"] = _page([_notice(1)], has_more=True)
        spec["cursor"] = {"before": "2026-12-18T10:00:05Z", "id": "cursor-id"}
    result = await gateway_page.evaluate(_DRIVER, spec)
    assert result["end"]["users"] == ["Check and save."]
    headers = gateway_page.locator("#chat-messages .tool-calls-header")
    assert await headers.all_text_contents() == ["2 tools used · 1 result unavailable", "1 tool used"]
    await headers.first.click()
    await headers.last.click()
    items = gateway_page.locator("#chat-messages :is(.message.assistant .message-content, .tool-call-name)")
    assert [s.strip() for s in await items.all_text_contents()] == [
        "First, check.", "✓ memory", "? search (result unavailable)",
        "Next, save.", "✓ write", "Done.",
    ] + (["notice 1"] if older_page else [])
    assert await gateway_page.locator(".tool-call-preview").all_text_contents() == ["stored", "saved"]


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


@pytest.mark.parametrize("state", PENDING_STATES)
@pytest.mark.parametrize("count,stream", [(50, False), (51, True), (101, False)])
@pytest.mark.parametrize("finish", ["before_scroll", "during_scroll", "still_pending"])
async def test_notices_only_cursor_respects_live_completion(gateway_page, state, count, stream, finish):
    """An exclusive older page cannot see an answer written after the cursor."""
    question = _question(
        state, error="Recovery in progress.",
        tool_calls=[{"name": "read_file", "has_result": True, "has_error": False}],
    )
    notices = [_notice(i, notice_id=f"id-{i}") for i in range(1, count + 1)]
    pages = []
    older = notices
    while len(older) >= 50:
        pages.append(_notice_page(older[-50:]))
        older = older[:-50]
    pages.append(_page([question, *older]))
    notice = {"type": "response", "data": {
        "thread_id": "M", "conversation_id": "T1", "content": "notice 1", "notice_id": "id-1",
    }}
    terminal = [
        {"type": "status", "data": {"thread_id": "T1", "message": "Done"}},
        {"type": "response", "data": {
            "thread_id": "T1", "message_id": "m1", "client_turn_id": "t1", "content": "the answer",
        }},
    ]
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "preload": pages[0], "pages": [{"body": page} for page in pages[1:]],
            "stream": stream, "scroll": True, "hold": True,
            "beforeLoad": [notice] + (terminal if finish == "before_scroll" else []),
            "duringLoad": terminal if finish == "during_scroll" else [],
            "afterLoad": [notice],
            "waitAfter": 1600 if finish == "before_scroll" and count == 50 else 20,
        },
    )

    pending = finish == "still_pending"
    expected = [n["response"] for n in notices] + ([] if pending else ["the answer"])
    assert result["mid"]["thinking"] is None
    assert result["mid"]["assistants"].count("the answer") == int(not pending)
    assert result["cursors"] == [[None, None]] + [
        [page["oldest_timestamp"], page["oldest_message_id"]] for page in pages[:-1]
    ]
    for snapshot in [result["loaded"], result["end"]]:
        assert snapshot["users"] == ["the question"]
        assert snapshot["tools"] == ["✓ read_file"]
        assert snapshot["assistants"] == expected
        assert snapshot["liveNoticeCounts"] == {}
        assert snapshot["thinking"] == ("Recovery in progress." if pending and not stream else None)
        assert snapshot["live"] == ("rendered suffix" if pending and stream else None)
        assert snapshot["streaming"] is (pending and stream)


async def test_new_send_supersedes_the_question_behind_a_notice_cursor(gateway_page):
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "preload": _notice_page([_notice(1, notice_id="n1")]),
            "send": "new question", "scroll": True,
            "pages": [{"body": _page([_question("Retrying", error="Earlier recovery")])}],
        },
    )
    assert result["end"]["users"] == ["the question", "new question"]
    assert result["end"]["thinking"] is None
    assert result["end"]["assistants"] == ["notice 1"]


@pytest.mark.parametrize("thread_id", ["T1", "T2"])
@pytest.mark.parametrize("event", [
    {"type": "status", "data": {"message": "Rejected"}},
    {"type": "error", "data": {"message": "Stopped"}},
    {"type": "turn_recovery", "data": {
        "failure_kind": "Model", "message": "Stopped", "recovery_state": "failed",
    }},
])
async def test_older_progress_respects_only_this_conversations_failure(gateway_page, thread_id, event):
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "preload": _notice_page([_notice(1, notice_id="n1")]),
            "beforeLoad": [{**event, "data": {**event["data"], "thread_id": thread_id}}],
            "scroll": True,
            "pages": [{"body": _page([_question("Retrying", error="Earlier recovery")])}],
        },
    )
    assert result["end"]["users"] == ["the question"]
    assert result["end"]["thinking"] == ("Earlier recovery" if thread_id == "T2" else None)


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


@pytest.mark.parametrize("local_send", [True, False])
@pytest.mark.parametrize("notice", [True, False])
async def test_page_already_carrying_the_answer_does_not_double_the_live_reply(
    gateway_page, local_send, notice,
):
    """The reply is written to history before it is delivered, so it renders once."""
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True,
            "send": "the question" if local_send else None,
            "preload": _page([_question()]) if not local_send else None,
            "pages": [{"body": _page([
                _question("Completed", response="the answer", started_at="$sent")
                if local_send else _question("Completed", response="the answer"),
                _notice(1),
            ])}],
            "afterLoad": (
                [{"type": "response", "data": {"thread_id": "T1", "content": "mission notice"}}]
                if notice else []
            ) + [
                {"type": "status", "data": {"thread_id": "T1", "message": "Done"}},
                {"type": "response", "data": {
                    "thread_id": "T1", "content": "the answer", "message_id": "m1",
                    "client_turn_id": "$sent" if local_send else "another-client",
                }},
            ],
        },
    )

    assert result["end"]["assistants"].count("the answer") == 1
    assert result["end"]["assistants"].count("notice 1") == 1
    assert result["end"]["assistants"].count("mission notice") == int(notice)
    assert result["end"]["responseRendered"] is True


@pytest.mark.parametrize("same_question", [True, False])
@pytest.mark.parametrize("same_answer", [True, False])
@pytest.mark.parametrize("stream", [True, False])
async def test_previous_answer_cannot_settle_a_new_local_send(
    gateway_page, same_question, same_answer, stream,
):
    previous = _question("Completed", response="previous answer")
    content = "the question" if same_question else "a new question"
    answer = "previous answer" if same_answer else "new answer"
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "preload": _page([previous]),
            "send": content,
            "stream": stream,
            "pages": [{"body": _page([previous, _notice(1)])}],
            "afterLoad": [
                {"type": "status", "data": {"thread_id": "T1", "message": "Done"}},
                {"type": "response", "data": {
                    "thread_id": "T1", "content": answer, "message_id": "sent-message",
                    "client_turn_id": "$sent",
                }},
            ],
            "waitAfter": 1600,
        },
    )

    assert result["end"]["assistants"] == ["previous answer", "notice 1", answer]
    assert result["end"]["responseRendered"] is True
    assert result["end"]["thinking"] is None
    assert result["end"]["streaming"] is False
    if stream:
        assert result["loaded"]["live"] == "rendered suffix"
        assert result["loaded"]["streaming"] is True


@pytest.mark.parametrize("same_question", [True, False])
async def test_current_history_answer_dedupes_when_previous_answer_is_identical(
    gateway_page, same_question,
):
    previous = _question("Completed", response="same answer")
    content = "the question" if same_question else "a new question"
    current = _question(
        "Completed", user_input=content, response="same answer", started_at="$sent",
    )
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "preload": _page([previous]),
            "send": content,
            "pages": [{"body": _page([previous, current])}],
            "afterLoad": [{"type": "response", "data": {
                "thread_id": "T1", "content": "same answer", "message_id": "sent-message",
                "client_turn_id": "$sent",
            }}],
        },
    )

    assert result["loaded"]["assistants"] == ["same answer", "same answer"]
    assert result["end"]["assistants"] == ["same answer", "same answer"]
    assert result["end"]["users"] == ["the question", content]


@pytest.mark.parametrize("state", PENDING_STATES)
async def test_notice_preserves_history_only_pending_indicator(gateway_page, state):
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "pages": [{"body": _page([_question(state)])}],
            "afterLoad": [{"type": "response", "data": {
                "thread_id": "T1", "content": "mission notice",
            }}],
        },
    )

    assert result["loaded"]["thinking"] is not None
    assert result["end"]["thinking"] == result["loaded"]["thinking"]
    assert result["end"]["assistants"] == ["mission notice"]
    assert result["end"]["responseRendered"] is False


@pytest.mark.parametrize("equal_timestamps", [True, False])
@pytest.mark.parametrize("preload", [True, False])
async def test_live_notice_occurrences_survive_stale_pages_until_persisted(
    gateway_page, equal_timestamps, preload,
):
    old = _notice(1)
    first_new = {**old, "started_at": old["started_at"] if equal_timestamps else "2026-12-18T10:00:06Z"}
    second_new = {**old, "started_at": old["started_at"] if equal_timestamps else "2026-12-18T10:00:07Z"}
    pending = _question()
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "preload": _page([pending, old]) if preload else None,
            "hold": True,
            "pages": [{"body": _page([pending, old])}],
            "duringLoad": [
                {"type": "response", "data": {"thread_id": "T1", "content": "notice 1"}},
                {"type": "response", "data": {"thread_id": "T1", "content": "notice 1"}},
            ],
            "refresh": [
                _page([pending, old]),
                _page([pending, old, first_new]),
                _page([pending, old, first_new]),
                _page([pending, old, first_new, second_new]),
                _page([pending, old, first_new, second_new]),
            ],
        },
    )

    for snapshot in [result["loaded"], *result["refreshed"]]:
        assert snapshot["assistants"] == ["notice 1"] * 3
        assert snapshot["thinking"] is not None
        assert snapshot["responseRendered"] is False


def _server_question(state, image=False, content="the question"):
    if image:
        content += (
            '\n\n<attachments>\n<attachment index="1" type="image" '
            'filename="image.png" mime="image/png">\n'
            '[Image attached — sent as visual content]\n</attachment>\n</attachments>'
        )
    return _question(
        state, user_input=content, started_at="$sent",
        response="the answer" if state == "Completed" else None,
    )


@pytest.mark.parametrize("state", PENDING_STATES + ["Completed", "Failed", "Interrupted"])
@pytest.mark.parametrize("stream", [False, True])
@pytest.mark.parametrize("image,offset", [(False, 100), (False, -1000), (True, 100), (True, -1000)])
async def test_progress_uses_server_state_without_later_sse(
    gateway_page, state, stream, image, offset,
):
    history = _page([_server_question(state, image), _notice(1)])
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "send": "the question",
            "image": image,
            "serverOffset": offset,
            "stream": stream,
            "pages": [{"body": history}],
            "refresh": [history, history],
        },
    )

    for snapshot in [result["loaded"], *result["refreshed"]]:
        assert snapshot["responseRendered"] is False
        assert snapshot["assistants"].count("notice 1") == 1
        if state in PENDING_STATES:
            assert snapshot["streaming"] is stream
            assert snapshot["live"] == ("rendered suffix" if stream else None)
            assert (snapshot["thinking"] is not None) is (not stream)
        else:
            assert snapshot["live"] is None
            assert snapshot["thinking"] is None
            assert snapshot["streaming"] is False
            assert snapshot["snapshotKept"] is False


@pytest.mark.parametrize("state", ["Completed", "Failed", "Interrupted"])
@pytest.mark.parametrize("image,offset,content", [
    (False, -1000, "the question"), (True, 100, "the question"), (True, -1000, ""),
])
async def test_observed_question_transition_settles_progress_without_sse(
    gateway_page, state, image, offset, content,
):
    terminal = _page([_server_question(state, image, content), _notice(1)])
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "send": content, "image": image, "serverOffset": offset, "stream": True,
            "pages": [{"body": _page([_server_question("Processing", image, content), _notice(1)])}],
            "refresh": [terminal, terminal],
        },
    )

    assert result["loaded"]["streaming"] is True
    for snapshot in result["refreshed"]:
        assert snapshot["live"] is None
        assert snapshot["thinking"] is None
        assert snapshot["streaming"] is False
        assert snapshot["snapshotKept"] is False


@pytest.mark.parametrize("preload", [False, True])
@pytest.mark.parametrize("stored_during_request", [False, True])
@pytest.mark.parametrize("equal_timestamps", [False, True])
@pytest.mark.parametrize("mission_thread", ["T1", "M"])
async def test_notice_identity_survives_first_page_and_both_persistence_orders(
    gateway_page, preload, stored_during_request, equal_timestamps, mission_thread,
):
    old = _notice(1, notice_id="00000000-0000-0000-0000-000000000001")
    new = _notice(
        1, notice_id="00000000-0000-0000-0000-000000000002",
        started_at=old["started_at"] if equal_timestamps else "2026-12-18T10:00:06Z",
    )
    pending = _question()
    initial = _page([pending, old] + ([new] if stored_during_request else []))
    persisted = _page([pending, old, new])
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "preload": _page([pending, old]) if preload else None,
            "hold": True,
            "pages": [{"body": initial}],
            "duringLoad": [{"type": "response", "data": {
                "thread_id": mission_thread, "conversation_id": "T1",
                "content": "notice 1", "notice_id": new["notice_id"],
            }}],
            "refresh": [initial, persisted, persisted],
        },
    )

    for snapshot in [result["loaded"], *result["refreshed"]]:
        assert snapshot["assistants"] == ["notice 1", "notice 1"]
        assert snapshot["thinking"] is not None
        assert snapshot["responseRendered"] is False
    assert result["end"]["liveNoticeCounts"] == {}


@pytest.mark.parametrize("mission_thread", ["T1", "M"])
async def test_notice_already_in_history_does_not_duplicate_its_late_event(
    gateway_page, mission_thread,
):
    notice = _notice(1, notice_id="00000000-0000-0000-0000-000000000002")
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "pages": [{"body": _page([_question(), notice])}],
            "afterLoad": [{"type": "response", "data": {
                "thread_id": mission_thread, "conversation_id": "T1",
                "content": "notice 1", "notice_id": notice["notice_id"],
            }}],
        },
    )
    assert result["end"]["assistants"] == ["notice 1"]
    assert result["end"]["thinking"] is not None
    assert result["end"]["responseRendered"] is False
    assert result["end"]["liveNoticeCounts"] == {}


@pytest.mark.parametrize("state", PENDING_STATES)
@pytest.mark.parametrize("stream", [False, True])
@pytest.mark.parametrize("preload", [False, True])
async def test_distinct_mission_origins_share_their_destination_overlay(
    gateway_page, state, stream, preload,
):
    old = _notice(1, notice_id="old-notice")
    pending = _question(state)
    stale = _page([pending, old])
    notices = [_notice(1, notice_id=f"notice-{i}") for i in range(40)]
    persisted = _page([pending, old, *notices])
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": stream, "preload": stale if preload else None,
            "hold": True, "pages": [{"body": stale}],
            "duringLoad": [{"type": "response", "data": {
                "thread_id": f"mission-{i}", "conversation_id": "T1",
                "content": "notice 1", "notice_id": notice["notice_id"],
            }} for i, notice in enumerate(notices)],
            "refresh": [stale, persisted, persisted],
        },
    )
    # A non-streaming fresh load shows a skeleton until its page returns.
    assert result["mid"]["assistants"].count("notice 1") == 40 + int(preload and stream)
    assert result["mid"]["liveNoticeCounts"] == {"T1": 40}
    for snapshot in [result["loaded"], *result["refreshed"]]:
        assert snapshot["assistants"] == ["notice 1"] * 41
        assert snapshot["streaming"] is stream
        assert (snapshot["thinking"] is not None) is (not stream)
        assert snapshot["responseRendered"] is False
    assert result["loaded"]["liveNoticeCounts"] == {"T1": 40}
    assert result["refreshed"][0]["liveNoticeCounts"] == {"T1": 40}
    assert result["end"]["liveNoticeCounts"] == {}


@pytest.mark.parametrize("origin", ["T1", "M"])
async def test_mission_notice_never_uses_the_visible_thread_as_destination(gateway_page, origin):
    notice = _notice(1, notice_id="notice-in-assistant")
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "stream": True, "hold": True,
            "pages": [{"body": _page([_question()])}],
            "duringLoad": [{"type": "response", "data": {
                "thread_id": origin, "conversation_id": "Assistant",
                "content": "notice 1", "notice_id": notice["notice_id"],
            }}],
            "refresh": [_page([_question()])],
            "visit": [
                {"threadId": "Assistant", "body": _page([])},
                {"threadId": "Assistant", "body": _page([notice])},
            ],
        },
    )
    for snapshot in [result["mid"], result["loaded"], result["end"]]:
        assert snapshot["assistants"] == []
        assert snapshot["streaming"] is True
        assert snapshot["responseRendered"] is False
        assert snapshot["unread"] == {"Assistant": 1}
        assert snapshot["liveNoticeCounts"] == {"Assistant": 1}
    for snapshot in result["visited"]:
        assert snapshot["assistants"] == ["notice 1"]
    assert result["visited"][-1]["liveNoticeCounts"] == {}
    assert result["visited"][-1]["unread"] == {}


async def test_deferred_job_reply_survives_switching_back_to_its_thread(gateway_page):
    """The Rust gateway test verifies this payload against the actual SSE frame."""
    fixture = STATIC.parent / "tests/fixtures/deferred_job_response.json"
    reply = json.loads(fixture.read_text(encoding="utf-8"))
    origin = reply["thread_id"]
    # The original turn is in history. The deferred result exists only on the live stream.
    history = _page([_question("Completed", response="Job started.")])
    other = _page([_question("Completed", response="Other conversation.")])
    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "pages": [{"body": other}],
            "visit": [
                {"threadId": origin, "body": history},
                {
                    "threadId": "T1",
                    "body": other,
                    "afterLoad": [{"type": reply["type"], "data": reply}],
                },
                {"threadId": origin, "body": history},
            ],
        },
    )
    before, away, returned = result["visited"]
    assert before["assistants"] == ["Job started."]
    assert away["assistants"] == ["Other conversation."]
    assert away["unread"] == {origin: 1}
    assert returned["assistants"] == ["Job started.", reply["content"]]
    assert returned["unread"] == {}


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

    # Persistence may lag the broadcast: preserve the actual live notice too.
    assert result["end"]["live"] == "rendered suffix"
    assert result["end"]["assistants"].count("notice 1") == 1
    assert result["end"]["assistants"].count("mission notice") == 1
    assert result["end"]["responseRendered"] is False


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


@pytest.mark.parametrize("delivery", ["before_load", "during_request", "after_paging", "both"])
@pytest.mark.parametrize("count", [49, 50, 51])
async def test_older_page_consumes_its_live_notice_copy(gateway_page, delivery, count):
    """An older page's row must consume its live copy, leaving one occurrence."""
    ids = [f"notice-{i}" for i in range(count)]
    first_page = _page([_question(), *[_notice(i, notice_id=nid) for i, nid in enumerate(ids[1:], start=2)]],
                       has_more=True)
    older_page = _page([_notice(1, notice_id=ids[0])])
    event = {"type": "response", "data": {
        "thread_id": "M", "conversation_id": "T1", "content": "notice 1", "notice_id": ids[0],
    }}

    spec = {
        "preload": first_page,
        "cursor": {"before": "2026-12-18T10:00:00Z", "id": "cursor-id"},
        "pages": [{"body": older_page}],
    }
    if delivery in ("before_load", "both"):
        spec["beforeLoad"] = [event]
    if delivery in ("during_request", "both"):
        spec["duringLoad"] = [event]
    if delivery == "after_paging":
        spec["afterLoad"] = [event]

    result = await gateway_page.evaluate(_DRIVER, spec)

    assert result["end"]["assistants"].count("notice 1") == 1
    assert result["end"]["liveNoticeCounts"] == {}


@pytest.mark.parametrize("count", [49, 50, 51])
async def test_equal_text_notices_keep_history_order_across_paging(gateway_page, count):
    """Distinct ids with identical text stay one row each, in history order."""
    ids = [f"same-{i}" for i in range(count)]
    first_page = _page([_question(), *[_notice(0, notice_id=nid) for nid in ids[1:]]], has_more=True)
    older_page = _page([_notice(0, notice_id=ids[0])])

    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "preload": first_page,
            "cursor": {"before": "2026-12-18T10:00:00Z", "id": "cursor-id"},
            "pages": [{"body": older_page}],
            "beforeLoad": [{"type": "response", "data": {
                "thread_id": "M", "conversation_id": "T1",
                "content": "notice 0", "notice_id": ids[0],
            }}],
        },
    )

    assert result["end"]["assistants"] == ["notice 0"] * count
    assert result["end"]["liveNoticeCounts"] == {}


async def test_late_delivery_of_an_older_page_id_stays_suppressed(gateway_page):
    """Once an older page carries a notice id, its later event renders nothing."""
    older_id = "older-notice"
    first_page = _page([_question(), _notice(2, notice_id="newer-notice")], has_more=True)
    older_page = _page([_notice(1, notice_id=older_id)])

    result = await gateway_page.evaluate(
        _DRIVER,
        {
            "preload": first_page,
            "cursor": {"before": "2026-12-18T10:00:00Z", "id": "cursor-id"},
            "pages": [{"body": older_page}],
            "afterLoad": [{"type": "response", "data": {
                "thread_id": "M", "conversation_id": "T1",
                "content": "notice 1", "notice_id": older_id,
            }}],
        },
    )

    assert result["end"]["assistants"].count("notice 1") == 1
    assert result["end"]["liveNoticeCounts"] == {}
