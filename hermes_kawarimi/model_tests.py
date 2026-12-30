"""Unit tests for the model dataclasses. No root or DB required."""

from __future__ import annotations

import unittest
from datetime import datetime, timezone

from hermes_kawarimi.model import (
    HermesAgentSnapshot,
    HermesMessage,
    HermesSession,
    MappedAgent,
    MappedConversation,
    MappedJob,
    MappedJobEvent,
    MappedMemoryDoc,
    MappedMessage,
)


class SnapshotCountsTest(unittest.TestCase):
    def test_message_count_sums_sessions(self) -> None:
        snap = HermesAgentSnapshot(source_path="/x")
        s1 = HermesSession(id="a", source="cli", started_at=1.0)
        s1.messages = [
            HermesMessage(id=1, role="user", content="hi", timestamp=1.0),
            HermesMessage(id=2, role="assistant", content="yo", timestamp=2.0),
        ]
        s2 = HermesSession(id="b", source="cli", started_at=3.0)
        s2.messages = [HermesMessage(id=3, role="user", content="q", timestamp=3.0)]
        snap.sessions = [s1, s2]
        self.assertEqual(snap.message_count, 3)


class MappedCountsTest(unittest.TestCase):
    def test_counts_and_message_count(self) -> None:
        now = datetime(2024, 1, 1, tzinfo=timezone.utc)
        conv = MappedConversation(
            id="c1", channel="cli", thread_id=None, started_at=now, last_activity=now
        )
        conv.messages = [
            MappedMessage(id="m1", conversation_id="c1", role="user", content="hi", created_at=now)
        ]
        agent = MappedAgent(
            memory_docs=[MappedMemoryDoc(path="SOUL.md", content="x")],
            conversations=[conv],
        )
        self.assertEqual(agent.message_count, 1)
        self.assertEqual(
            agent.counts(),
            {
                "memory_docs": 1,
                "conversations": 1,
                "messages": 1,
                "jobs": 0,
                "job_events": 0,
                "secrets": 0,
                "settings": 0,
                "skills": 0,
                "provider_facts": 0,
            },
        )

    def test_job_events_are_summed_across_jobs(self) -> None:
        job = MappedJob(id="j1", title="t", description="d", status="pending")
        job.events = [
            MappedJobEvent(id=1, event_type="hermes_task", data={}),
            MappedJobEvent(id=2, event_type="hermes_comment", data={}),
        ]
        agent = MappedAgent(jobs=[job])
        self.assertEqual(agent.counts()["jobs"], 1)
        self.assertEqual(agent.counts()["job_events"], 2)

    def test_provider_facts_are_summed_per_provider(self) -> None:
        agent = MappedAgent(provider_facts={"mem0": 7062, "enfold": 6})
        self.assertEqual(agent.counts()["provider_facts"], 7068)


if __name__ == "__main__":
    unittest.main()
