# Consolidated: synchronous worker jobs

> **Status: PARTIALLY-FIXED (2026-12-20; severity Medium, WI#1259).**
> A routed wait can release the turn with a reserved reply slot. Inline
> fallbacks still defer same-thread messages. See
> [`BUG-agent-worker-lifecycle.md`](BUG-agent-worker-lifecycle.md#1-synchronous-worker-jobs-built-in-and-external).

This compatibility pointer preserves historical links. The full original
repro, root cause, and current `wait=true` analysis were folded into the
canonical document.
