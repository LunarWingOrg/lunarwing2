# E2E test bugs and retired fixtures

> **Overall status: PARTIAL (2026-12-20, `39fac98a1`).** The production
> greeting and tool-test cleanup fixes are in the tree. The Gmail OAuth
> fixture was retired.
>
> **Severity: Low.** Both bootstrap tests remain ignored. The clipboard
> test collected, but browser behavior remains unverified. No new work item
> was opened.

This consolidates the four `BUG-e2e-*` reports. Status is per section so a
resolved test does not get reported as an active production failure.

## 1. Bootstrap greeting tests

**Status: PARTIAL (source inspection).** The production greeting fix is in
place. Both E2E tests remain ignored because the broadcast can race with
test-channel readiness.

### Former failure

`bootstrap_greeting_fires` and
`bootstrap_onboarding_clears_bootstrap` previously waited on a channel response
that was not observed. The old report pointed at
`tests/e2e_advanced_traces.rs:828/862`, `BOOTSTRAP.md`, and a greeting containing
"chief of staff"; those paths and text are stale.

The observed assertion messages were `bootstrap greeting should produce a
response` and `bootstrap greeting should arrive`. The original root-cause
hypotheses were a DB/SSE-versus-channel path mismatch or a subscription-ordering
race; the current explicit gateway broadcast resolves that divergence.

### Current path and evidence

- For a pending bootstrap with a store and conversation ID, `Agent::run`
  persists the greeting before starting channels
  (`ic/src/agent/agent_loop.rs:731-759`).
- After startup it registers that thread and broadcasts the greeting with
  its `thread_id` to the gateway (`ic/src/agent/agent_loop.rs:1250-1267`).
- `TestRigBuilder::with_bootstrap()` preserves the pending flag and installs a
  gateway-named test channel
  (`ic/tests/support/test_rig.rs:595-599,763-767,964-971`).
- `bootstrap_greeting_fires` and `bootstrap_onboarding_clears_bootstrap`
  both carry `#[ignore]` (`ic/tests/e2e_advanced_traces.rs:761-762,805-806`).
  The greeting text comes from `ic/src/workspace/seeds/GREETING.md`.

Unit tests check the pending flag after `seed_if_empty()`
(`ic/src/workspace/mod.rs:6424-6483`). Verifying delivery in the rig still
requires resolving the readiness race and re-enabling both tests.

## 2. Clipboard copy test

**Status: UNVERIFIED (possibly still environment-sensitive).**

The test remains collected at
`ic/tests/e2e/scenarios/test_chat.py:79-117`. It creates a synthetic `copy`
event with an in-memory `clipboardData` object
(`test_chat.py:95-109`); it does not call `navigator.clipboard` or request
browser clipboard permissions. The production handler only requires a selected
chat range and event clipboard data, then writes `text/plain`
(`ic/src/channels/web/static/app.js:1314-1327`; it also validates that both
selection endpoints lie inside `#chat-messages`).

Consequently, the old claim that setup fails because headless Chromium lacks
clipboard permissions is not supported by the current source. In the
2026-12-20 check, pytest collected the test. Its browser fixture imports
Playwright only when invoked (`ic/tests/e2e/conftest.py:675-685`). A browser
run in the supported CI image is still needed to check the synthetic event.

The original proposed remedies remain useful only if a browser failure returns:
grant `clipboard-read`/`clipboard-write`, use `navigator.clipboard` after
explicit permission, or skip only in an environment that demonstrably cannot
dispatch the synthetic event. None is present or justified by current source.

The original report's setup symptom was a Playwright timeout/permission error,
not a production copy failure. Its affected files were `test_chat.py` and
`conftest.py`; those paths remain the ones to inspect if a real browser run
fails.

## 3. Gmail OAuth URL-parameter fixture

**Status: FIXED / RETIRED (test surface removed).**

The six named tests and their `installed_gmail` fixture are absent from the
current tree. Release history records the removal of the Gmail-based
scenarios (`docs/releases/RELEASE-v1.1.2.md:106-116`).
For provenance, the retired test names were:

- `test_oauth_url_parameters.py::test_oauth_url_has_client_id_not_clientid`
- `test_oauth_url_parameters.py::test_oauth_url_has_required_parameters`
- `test_oauth_url_parameters.py::test_oauth_url_has_extra_params`
- `test_oauth_url_parameters.py::test_oauth_url_is_valid_google_oauth`
- `test_oauth_url_parameters.py::test_oauth_url_state_is_unique`
- `test_oauth_url_parameters.py::test_oauth_url_escaping`

Current OAuth coverage uses mock/MCP and UI fixtures instead:

- `ic/tests/e2e/conftest.py:190-191,523-524,623-626` wires a mock OAuth
  exchange into the relevant server fixtures.
- `ic/tests/e2e/scenarios/test_mcp_auth_flow.py:147-242` covers the mocked auth
  flow.
- `ic/tests/e2e/scenarios/test_extensions.py:561-596,747-780,857-864,1180-1201`
  covers UI OAuth cards/popups, and `:1303-1331` rejects unsafe URL schemes.

The historical proxy/download failure and missing `wasm-tools` explanation is
preserved here for provenance, but there is no current `test_oauth_url_parameters.py`
failure to reproduce.

The historical setup error was:

```text
AssertionError: Install failed: Primary install failed: Download failed: error sending request
for url (WASM artifact download URL);
fallback install also failed: Installation failed: 'gmail' requires building from source.
```

The fixture could not reach the artifact without a proxy, and the
`wasm-tools`/`cargo-component` source fallback was unavailable. The same setup
root cause affected all 20 `test_wasm_lifecycle.py` cases and
`test_extension_oauth.py::test_oauth_install_gmail`. Its old remediation choices
were proxy injection, prebuilt local artifacts, or a mocked install fixture;
current mock/MCP coverage supersedes them.

The old fixture named six URL assertions (`client_id`, required/extra
parameters, Google validity, state uniqueness, and escaping). Because the
fixture and Gmail bundle were removed, those exact assertions cannot be
reproduced in the current suite.

## 4. Tool execution timeout

**Status: FIXED (static verification; E2E execution not run).**

The named tests remain at
`ic/tests/e2e/scenarios/test_tool_execution.py:76-115`. The mock LLM still
recognizes `echo` and `time` (`ic/tests/e2e/mock_llm.py:26-37`) and returns a
follow-up summary for a tool result (`mock_llm.py:233-238`). The contaminating
approval scenario now denies its pending approval during cleanup
(`ic/tests/e2e/scenarios/test_tool_approval.py:190-195`), which releases the
agent loop for subsequent tests. The old blank "Verify fix" section and its
older line ranges are removed from the canonical record.

The former diagnosis considered a missing mock-LLM follow-up, slow SSE delivery,
or an insufficient 30-second timeout. Current `mock_llm.py` explicitly converts
a tool result into a second text response. Those hypotheses are historical; the
pending-approval leak was the documented resolution.

The original symptom was a 30-second Playwright `wait_for_function` timeout for
`test_builtin_echo_tool` and `test_builtin_time_tool`, while the non-tool test
passed. The current helper still waits for a new assistant element and the mock
follow-up path now supplies the expected fragment.

## Verification record

The August 2026 checks (`7e813db4`, `2d10832a`, `57e8a36f`) relied on
source inspection. The environment then lacked pytest and Playwright, so
collection could not begin.

On 2026-12-20 the review follow-up used pytest 9.1.1 in two isolated Python
environments with the same export of `ic/tests/e2e`. From that directory:

| Environment | Collection command | Result |
|---|---|---|
| Without Playwright or pytest-playwright | `python3 -m pytest scenarios/test_chat.py --collect-only -q` | 9 tests collected, including `test_copy_from_chat_forces_plain_text` |
| Without Playwright or pytest-playwright | `python3 -m pytest --collect-only -q` | 129 tests collected, 4 import errors (exit 2) |
| All required `pyproject.toml` dependencies installed | `python3 -m pytest --collect-only -q` | 314 tests collected, no errors |

Four modules import `playwright.async_api` during collection:
`scenarios/test_job_activity_prompt.py:19`, `scenarios/test_prompt_editor.py:14`,
`scenarios/test_reconnect_foreground_turn.py:14` and
`scenarios/test_tool_execution.py:8`. These modules accounted for the
additional 185 cases in the complete environment. No E2E test body, browser
or daemon ran.
