# Consolidated: bootstrap greeting E2E tests

> **Status: PARTIAL (2026-12-20).** See
> [`BUG-e2e-test-bugs.md`](BUG-e2e-test-bugs.md#1-bootstrap-greeting-tests).

Production persists and broadcasts the greeting. Both E2E tests remain ignored
because the broadcast can race with test-channel readiness
(`ic/tests/e2e_advanced_traces.rs:761,805`).
