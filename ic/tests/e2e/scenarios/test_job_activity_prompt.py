"""WI#1222 — Jobs -> Activity prompt responses with controlled ordering.

Drives the shipped gateway assets and the real Send / Enter / Done handlers in
headless Chromium, holding the response to POST /api/jobs/{id}/prompt. No
daemon is involved: the gateway's own app.js is served from disk and every
other route is stubbed, so each case is a deterministic local UI check.

A response may only act on the view and the submission that produced it, and
a newer unsent draft must survive a normal Send.
"""

import asyncio
import json
import mimetypes
from pathlib import Path
from urllib.parse import urlparse

import pytest
from playwright.async_api import async_playwright, expect


STATIC = Path(__file__).resolve().parents[3] / "src/channels/web/static"
TOKEN = "job-activity-test-token"
ORIGIN = "http://job-activity.test"

# Two running external-worker jobs that both advertise the prompt capability.
JOBS = {
    "job-a": {
        "id": "job-a",
        "title": "Job A",
        "state": "in_progress",
        "job_mode": "external:opencode",
        "created_at": "2026-12-18T10:00:00Z",
    },
    "job-b": {
        "id": "job-b",
        "title": "Job B",
        "state": "in_progress",
        "job_mode": "external:opencode",
        "created_at": "2026-12-18T10:01:00Z",
    },
}

SUMMARY = {
    "total": 2,
    "pending": 0,
    "in_progress": 2,
    "completed": 0,
    "failed": 0,
    "stuck": 0,
}


def detail(job_id):
    return {
        **JOBS[job_id],
        "description": "",
        "user_id": "owner",
        "started_at": "2026-12-18T10:00:00Z",
        "completed_at": None,
        "elapsed_secs": 60,
        "project_dir": None,
        "browse_url": None,
        "transitions": [],
        "can_restart": False,
        "can_prompt": True,
        "job_kind": "sandbox",
    }


@pytest.fixture(scope="session")
async def activity_browser():
    async with async_playwright() as playwright:
        browser = await playwright.chromium.launch()
        yield browser
        await browser.close()


@pytest.fixture
async def activity_ui(activity_browser):
    context = await activity_browser.new_context(viewport={"width": 1280, "height": 900})
    page = await context.new_page()
    errors = []
    page.on("pageerror", lambda error: errors.append(str(error)))
    # Every prompt POST is parked here until the test releases it, so the
    # response order is fully under the test's control.
    state = {
        "prompts": [],
        "terminals": [],
        "drafts": {},
        "errors": errors,
    }

    async def route_request(route):
        url = urlparse(route.request.url)
        path = url.path
        if path.startswith("/api/jobs/") and path.endswith("/prompt"):
            job_id = path.split("/")[3]
            body = route.request.post_data_json
            held = {
                "job_id": job_id,
                "content": body["content"],
                "done": body["done"],
                "started": asyncio.Event(),
                "released": asyncio.Event(),
                "status": 200,
            }
            state["prompts"].append(held)
            held["started"].set()
            await held["released"].wait()
            if held["status"] == 200:
                await route.fulfill(
                    status=200,
                    content_type="application/json",
                    body=json.dumps({"status": "queued", "job_id": job_id, "seq": 1}),
                )
            else:
                await route.fulfill(
                    status=held["status"],
                    content_type="text/plain",
                    body="External worker control queue is full",
                )
            return

        if path in ("/api/jobs", "/api/jobs/"):
            data = {"jobs": list(JOBS.values())}
        elif path == "/api/jobs/summary":
            data = SUMMARY
        elif path.startswith("/api/jobs/") and path.endswith("/events"):
            job_id = path.split("/")[3]
            data = {"job_id": job_id, "events": []}
        elif path.startswith("/api/jobs/"):
            job_id = path.split("/")[3]
            if job_id not in JOBS:
                await route.fulfill(status=404, body="Job not found")
                return
            data = detail(job_id)
        elif path == "/api/chat/threads":
            data = {"threads": []}
        elif path == "/api/gateway/status":
            data = {"status": "running", "skills_enabled": False}
        elif path == "/api/skills":
            data = {"skills": []}
        elif path == "/api/logs/level":
            data = {"level": "info"}
        elif path.startswith("/api/settings/"):
            await route.fulfill(status=404, body="Not found")
            return
        elif path.endswith("/events"):
            await route.fulfill(content_type="text/event-stream", body=": connected\n\n")
            return
        elif not path.startswith("/api/"):
            asset = STATIC / (path.lstrip("/") or "index.html")
            if asset.is_file() and asset.resolve().is_relative_to(STATIC):
                await route.fulfill(
                    path=asset,
                    content_type=mimetypes.guess_type(str(asset))[0] or "application/octet-stream",
                )
            else:
                await route.fulfill(status=404, body="Not found")
            return
        else:
            data = {}
        await route.fulfill(
            status=200, content_type="application/json", body=json.dumps(data)
        )

    await page.route(f"{ORIGIN}/**", route_request)
    await page.goto(f"{ORIGIN}/")
    assert not errors, errors
    await page.locator("#token-input").fill(TOKEN)
    await page.locator("#auth-connect-btn").click()
    await expect(page.locator("#auth-screen")).to_be_hidden()
    await page.locator('[data-tab="jobs"]').click()
    await expect(page.locator("#jobs-tbody tr.job-row")).to_have_count(2)
    yield page, state
    await context.close()
    assert not errors, errors


# --- helpers ---------------------------------------------------------------


async def open_job(page, job_id):
    await page.locator(f'tr.job-row[data-id="{job_id}"]').click()
    await expect(page.locator(".job-detail-header h2")).to_have_text(JOBS[job_id]["title"])
    await expect(page.locator("#activity-prompt-input")).to_be_visible()


async def go_back(page):
    await page.locator('[data-action="close-job-detail"]').click()
    await expect(page.locator("#jobs-tbody tr.job-row")).to_have_count(2)


async def await_prompt(state, index=0):
    held = state["prompts"][index]
    await asyncio.wait_for(held["started"].wait(), timeout=5)
    return held


async def settle(page, held, status=200):
    """Release one parked prompt response and let its callbacks run."""
    held["status"] = status
    held["released"].set()
    await page.wait_for_timeout(150)


async def controls(page):
    return {
        "input": await page.locator("#activity-prompt-input").count(),
        "send": await page.locator("#activity-send-btn").count(),
        "done": await page.locator("#activity-done-btn").count(),
        "draft": await page.locator("#activity-prompt-input").input_value()
        if await page.locator("#activity-prompt-input").count()
        else None,
        "notice": await page.locator("#activity-prompt-error").inner_text()
        if await page.locator("#activity-prompt-error").count()
        else "",
        "notice_hidden": await page.locator("#activity-prompt-error").is_hidden()
        if await page.locator("#activity-prompt-error").count()
        else True,
        "done_signal": await page.locator("#activity-input-bar .activity-status").count(),
        "rows": await page.locator("#activity-terminal .activity-event").count(),
        "title": await page.locator(".job-detail-header h2").inner_text(),
    }


async def assert_job_b_intact(page, draft="B draft"):
    """Job B keeps its own controls, draft and Activity, with no A feedback."""
    assert await controls(page) == {
        "input": 1,
        "send": 1,
        "done": 1,
        "draft": draft,
        "notice": "",
        "notice_hidden": True,
        "done_signal": 0,
        "rows": 0,
        "title": "Job B",
    }


# --- cross-job: a delayed response for A must not reach B -------------------


async def test_late_done_for_a_keeps_b_controls_and_draft(activity_ui):
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-done-btn").click()
    held = await await_prompt(state)
    assert (held["job_id"], held["content"], held["done"]) == ("job-a", "(done)", True)

    await go_back(page)
    await open_job(page, "job-b")
    await page.locator("#activity-prompt-input").fill("B draft")
    await settle(page, held, 200)

    await assert_job_b_intact(page)
    assert [p["job_id"] for p in state["prompts"]] == ["job-a"]


async def test_late_rejection_for_a_stays_out_of_b_activity(activity_ui):
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("for A")
    await page.locator("#activity-send-btn").click()
    held = await await_prompt(state)

    await go_back(page)
    await open_job(page, "job-b")
    await page.locator("#activity-prompt-input").fill("B draft")
    await settle(page, held, 429)

    await assert_job_b_intact(page)


async def test_late_done_for_a_keeps_b_after_leaving_and_returning(activity_ui):
    """The same job reopened is a new view; an old response cannot touch it."""
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-done-btn").click()
    held = await await_prompt(state)

    await page.locator(".job-detail-tabs button", has_text="Overview").click()
    await page.locator(".job-detail-tabs button", has_text="Activity").click()
    await expect(page.locator("#activity-prompt-input")).to_be_visible()
    await page.locator("#activity-prompt-input").fill("A newer draft")
    await settle(page, held, 200)

    assert await controls(page) == {
        "input": 1,
        "send": 1,
        "done": 1,
        "draft": "A newer draft",
        "notice": "",
        "notice_hidden": True,
        "done_signal": 0,
        "rows": 0,
        "title": "Job A",
    }


async def test_reopening_a_does_not_show_the_old_rejection(activity_ui):
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("for A")
    await page.locator("#activity-prompt-input").press("Enter")
    held = await await_prompt(state)

    await go_back(page)
    await open_job(page, "job-a")
    await settle(page, held, 429)

    assert await controls(page) == {
        "input": 1,
        "send": 1,
        "done": 1,
        "draft": "",
        "notice": "",
        "notice_hidden": True,
        "done_signal": 0,
        "rows": 0,
        "title": "Job A",
    }


# --- same view: current behaviour is preserved ------------------------------


async def test_successful_send_clears_the_submitted_text(activity_ui):
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("first")
    await page.locator("#activity-send-btn").click()
    held = await await_prompt(state)
    await settle(page, held, 200)

    assert await page.locator("#activity-prompt-input").input_value() == ""
    assert await page.locator("#activity-prompt-error").is_hidden()


async def test_rejection_keeps_the_text_and_is_visible(activity_ui):
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("keep me")
    await page.locator("#activity-send-btn").click()
    held = await await_prompt(state)
    await settle(page, held, 429)

    assert await page.locator("#activity-prompt-input").input_value() == "keep me"
    await expect(page.locator("#activity-prompt-error")).to_be_visible()
    await expect(page.locator("#activity-prompt-error")).to_contain_text("Failed to send")
    assert await page.locator("#activity-terminal .activity-event").count() == 1


async def test_done_replaces_the_controls_in_the_originating_view(activity_ui):
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-done-btn").click()
    held = await await_prompt(state)
    await settle(page, held, 200)

    assert await page.locator("#activity-prompt-input").count() == 0
    await expect(page.locator("#activity-input-bar .activity-status")).to_have_text(
        "Done signal sent"
    )


async def test_empty_send_is_not_submitted(activity_ui):
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("   ")
    await page.locator("#activity-send-btn").click()
    await page.wait_for_timeout(100)
    assert state["prompts"] == []


# --- same view: a newer draft must survive ---------------------------------


async def test_success_keeps_a_newer_draft(activity_ui):
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("first")
    await page.locator("#activity-send-btn").click()
    held = await await_prompt(state)
    await page.locator("#activity-prompt-input").fill("second")
    await settle(page, held, 200)

    assert await page.locator("#activity-prompt-input").input_value() == "second"


async def test_success_keeps_a_retyped_identical_draft(activity_ui):
    """Text equality cannot tell an unedited draft from a retyped one."""
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("first")
    await page.locator("#activity-send-btn").click()
    held = await await_prompt(state)
    await page.locator("#activity-prompt-input").fill("other")
    await page.locator("#activity-prompt-input").fill("first")
    await settle(page, held, 200)

    assert await page.locator("#activity-prompt-input").input_value() == "first"


@pytest.mark.parametrize("first_arrives_first", [True, False])
async def test_superseded_success_keeps_the_newer_draft_in_both_orders(
    activity_ui, first_arrives_first
):
    """Accept the first request, reject the second, in either arrival order.

    The superseded submission must not clear the text the newest submission
    still owns, and only the newest submission may report the failure.
    """
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("first")
    await page.locator("#activity-send-btn").click()
    first = await await_prompt(state, 0)

    await page.locator("#activity-prompt-input").fill("second")
    await page.locator("#activity-send-btn").click()
    second = await await_prompt(state, 1)
    assert [p["content"] for p in state["prompts"]] == ["first", "second"]

    if first_arrives_first:
        await settle(page, first, 200)
        assert await page.locator("#activity-prompt-input").input_value() == "second"
        await settle(page, second, 429)
    else:
        await settle(page, second, 429)
        assert await page.locator("#activity-prompt-input").input_value() == "second"
        await settle(page, first, 200)

    await expect(page.locator("#activity-prompt-input")).to_have_value("second")
    await expect(page.locator("#activity-prompt-error")).to_be_visible()
    await expect(page.locator("#activity-prompt-error")).to_contain_text("Failed to send")
    assert await page.locator("#activity-terminal .activity-event").count() == 1


async def test_newest_submission_success_still_clears_its_own_text(activity_ui):
    """A superseded rejection must not suppress the newest submission's clear."""
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("first")
    await page.locator("#activity-send-btn").click()
    first = await await_prompt(state, 0)

    await page.locator("#activity-prompt-input").fill("second")
    await page.locator("#activity-send-btn").click()
    second = await await_prompt(state, 1)

    await settle(page, first, 429)
    await expect(page.locator("#activity-prompt-error")).to_be_hidden()
    assert await page.locator("#activity-prompt-input").input_value() == "second"
    await settle(page, second, 200)
    await expect(page.locator("#activity-prompt-input")).to_have_value("")
    await expect(page.locator("#activity-prompt-error")).to_be_hidden()
    assert await page.locator("#activity-terminal .activity-event").count() == 0


# --- the rejection stays visible under a filter ----------------------------


async def test_rejection_is_visible_while_activity_is_filtered(activity_ui):
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-type-filter").select_option("message")
    await page.locator("#activity-prompt-input").fill("filtered")
    await page.locator("#activity-send-btn").click()
    held = await await_prompt(state)
    await settle(page, held, 429)

    await expect(page.locator("#activity-prompt-error")).to_be_visible()
    await expect(page.locator("#activity-prompt-error")).to_contain_text("Failed to send")
    # The user's filter is preserved and still hides the terminal status row.
    assert await page.locator("#activity-type-filter").input_value() == "message"
    assert not await page.locator("#activity-terminal .activity-event").first.is_visible()
    await expect(page.locator("#activity-prompt-input")).to_have_value("filtered")


async def test_rejection_survives_a_new_submission_attempt(activity_ui):
    """A new submission retires the old notice and clears nothing else."""
    page, state = activity_ui
    await open_job(page, "job-a")
    await page.locator("#activity-prompt-input").fill("one")
    await page.locator("#activity-send-btn").click()
    first = await await_prompt(state, 0)
    await settle(page, first, 429)
    await expect(page.locator("#activity-prompt-error")).to_be_visible()

    await page.locator("#activity-send-btn").click()
    second = await await_prompt(state, 1)
    await expect(page.locator("#activity-prompt-error")).to_be_hidden()
    assert await page.locator("#activity-prompt-input").input_value() == "one"
    await settle(page, second, 200)
    assert await page.locator("#activity-prompt-input").input_value() == ""
