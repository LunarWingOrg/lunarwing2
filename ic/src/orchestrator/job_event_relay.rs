//! Owner-scoped relay from the orchestrator job event channel to the gateway SSE manager.
//!
//! Container jobs and external workers publish `(job_id, owner_id, event)` on one
//! shared broadcast channel (WI#1209). The gateway forwards each entry to the owning
//! browser subscriber only. A receiver that falls behind has its oldest entries
//! overwritten and is told so with [`RecvError::Lagged`]; that is recoverable, so the
//! relay keeps going with whatever is still retained plus everything that arrives
//! afterwards. Overwritten entries are counted, never replayed. Only a dropped
//! sender ([`RecvError::Closed`]) ends the relay.

use std::sync::Arc;

use tokio::sync::broadcast::{self, error::RecvError};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::channels::web::sse::SseManager;
use crate::channels::web::types::SseEvent;

/// Capacity of the shared job event channel. One entry past this overwrites the
/// oldest entry of a receiver that has not caught up yet.
pub const JOB_EVENT_CHANNEL_CAPACITY: usize = 256;

/// One job event on the shared channel: the job it belongs to, its owner, the event.
pub type JobEvent = (Uuid, String, SseEvent);

/// Spawn the gateway relay for the job event channel.
///
/// The returned handle finishes when the last sender is dropped.
pub fn spawn_job_event_relay(
    rx: broadcast::Receiver<JobEvent>,
    sse: Arc<SseManager>,
) -> JoinHandle<()> {
    tokio::spawn(relay_job_events(rx, sse))
}

/// Forward every job event to its owner until the channel is closed.
pub async fn relay_job_events(mut rx: broadcast::Receiver<JobEvent>, sse: Arc<SseManager>) {
    loop {
        match rx.recv().await {
            Ok((_job_id, owner, event)) => {
                // Job events are per-owner data (WI#1209): never fall back to a
                // global broadcast when the owner is unknown, and never let an
                // unscoped subscriber see them.
                sse.broadcast_owner_scoped(Some(owner.as_str()), event);
            }
            Err(RecvError::Lagged(missed)) => {
                // Recoverable: the oldest entries were overwritten while this
                // receiver was behind. Continue with the retained entries and
                // later ones; the lost ones are counted, never replayed, and
                // their content is never logged.
                tracing::warn!(
                    missed,
                    "Job event relay lagged; oldest job events were dropped, relaying continues"
                );
            }
            Err(RecvError::Closed) => {
                tracing::info!("Job event channel closed; gateway relay exiting");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::Stream;
    use futures::StreamExt;

    use super::*;
    use crate::channels::web::sse::ScopedEvent;

    /// Payload marker used to prove that relayed content never reaches the wrong
    /// subscriber and never shows up in the lag log.
    const PAYLOAD: &str = "job-payload";

    /// Owners cycle through two named identities and one unknown (empty) owner.
    const OWNERS: [&str; 3] = ["alice", "bob", ""];

    /// Wide enough that the browser side never lags, so the only lag under test
    /// is the one on the shared job event channel.
    const SSE_TEST_CAPACITY: usize = 4096;

    fn job_event(owner: &str, n: usize) -> JobEvent {
        (
            Uuid::new_v4(),
            owner.to_string(),
            SseEvent::JobStatus {
                event_id: None,
                job_id: "job-1".to_string(),
                message: format!("{PAYLOAD}-{n}"),
            },
        )
    }

    fn owner_for(n: usize) -> &'static str {
        OWNERS[n % OWNERS.len()]
    }

    fn send(tx: &broadcast::Sender<JobEvent>, owner: &str, n: usize) {
        // Safety: test-only; the relay receiver is alive for every send below.
        tx.send(job_event(owner, n)).expect("relay receiver alive");
    }

    /// The next event on `stream`, failing instead of hanging.
    async fn next_event<S>(stream: &mut S) -> SseEvent
    where
        S: Stream<Item = SseEvent> + Unpin,
    {
        tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("event arrives before the timeout")
            .expect("stream stays open")
    }

    async fn next_job_status<S>(stream: &mut S) -> String
    where
        S: Stream<Item = SseEvent> + Unpin,
    {
        match next_event(stream).await {
            SseEvent::JobStatus { message, .. } => message,
            other => panic!("unexpected event: {other:?}"),
        }
    }

    fn retained_for(owner: &str) -> Vec<String> {
        (1..=JOB_EVENT_CHANNEL_CAPACITY)
            .filter(|n| owner_for(*n) == owner)
            .map(|n| format!("{PAYLOAD}-{n}"))
            .collect()
    }

    /// A manager whose sender survives the startup handoff, as `rebuild_state`
    /// does in `channels::web`.
    fn handoff_pair() -> (Arc<SseManager>, SseManager) {
        let (sse_tx, _) = broadcast::channel::<ScopedEvent>(SSE_TEST_CAPACITY);
        let captured = Arc::new(SseManager::from_sender(sse_tx.clone()));
        (captured, SseManager::from_sender(sse_tx))
    }

    /// The production relay must survive a lag at the capacity boundary: after
    /// the oldest entry is overwritten it still delivers every retained entry to
    /// its own owner, in order, then a later event, and it stops only when the
    /// sender is dropped.
    #[tokio::test]
    async fn relay_survives_lag_and_exits_on_closed_sender() {
        let (captured, rebuilt) = handoff_pair();

        let mut alice = Box::pin(
            rebuilt
                .subscribe_raw(Some("alice".to_string()))
                .expect("subscribe"),
        );
        let mut bob = Box::pin(
            rebuilt
                .subscribe_raw(Some("bob".to_string()))
                .expect("subscribe"),
        );
        let mut unscoped = Box::pin(rebuilt.subscribe_raw(None).expect("subscribe"));

        let (tx, _initial_rx) = broadcast::channel::<JobEvent>(JOB_EVENT_CHANNEL_CAPACITY);
        // Subscribe before the burst so the relay starts at the oldest entry and
        // is guaranteed to lag: one send past capacity overwrites entry 0.
        let rx = tx.subscribe();
        for n in 0..=JOB_EVENT_CHANNEL_CAPACITY {
            send(&tx, owner_for(n), n);
        }

        let relay = spawn_job_event_relay(rx, Arc::clone(&captured));

        // Retained entries (1..=capacity) reach their own owner, in order.
        let mut alice_seen = Vec::new();
        let mut bob_seen = Vec::new();
        for n in 1..=JOB_EVENT_CHANNEL_CAPACITY {
            match owner_for(n) {
                "alice" => alice_seen.push(next_job_status(&mut alice).await),
                "bob" => bob_seen.push(next_job_status(&mut bob).await),
                _ => {}
            }
        }

        assert_eq!(alice_seen, retained_for("alice"), "alice keeps her events");
        assert_eq!(bob_seen, retained_for("bob"), "bob keeps his events");
        let overwritten = format!("{PAYLOAD}-0");
        assert!(
            !alice_seen.contains(&overwritten) && !bob_seen.contains(&overwritten),
            "the overwritten entry is not replayed"
        );

        // A later event still arrives, and only for its own owner.
        send(&tx, "alice", 1_000);
        send(&tx, "bob", 1_001);
        send(&tx, "", 1_002);
        assert_eq!(next_job_status(&mut alice).await, format!("{PAYLOAD}-1000"));
        assert_eq!(next_job_status(&mut bob).await, format!("{PAYLOAD}-1001"));

        // The unknown owner is dropped, not widened: an unscoped subscriber only
        // ever sees the global heartbeat that follows.
        rebuilt.broadcast(SseEvent::Heartbeat);
        for stream in [&mut alice, &mut bob, &mut unscoped] {
            assert!(matches!(next_event(stream).await, SseEvent::Heartbeat));
        }

        // Closure ends the relay cleanly.
        drop(tx);
        tokio::time::timeout(Duration::from_secs(10), relay)
            .await
            .expect("relay exits once the sender is dropped")
            .expect("relay task joins");
    }

    /// Lag is accounted for by count only: the warning names the number of lost
    /// entries and never carries job payload, and the relay keeps running while
    /// the sender is alive.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn lag_is_counted_without_event_content() {
        let sse = Arc::new(SseManager::new());
        let (tx, _initial_rx) = broadcast::channel::<JobEvent>(JOB_EVENT_CHANNEL_CAPACITY);
        let rx = tx.subscribe();
        for n in 0..=JOB_EVENT_CHANNEL_CAPACITY {
            send(&tx, "alice", n);
        }

        // Driven inline (not spawned) so the test's span captures the relay logs.
        let relayed = tokio::time::timeout(
            Duration::from_millis(250),
            relay_job_events(rx, Arc::clone(&sse)),
        )
        .await;
        assert!(
            relayed.is_err(),
            "the relay must keep running while the sender is alive"
        );

        logs_assert(|lines: &[&str]| {
            let lag_lines: Vec<&&str> = lines.iter().filter(|l| l.contains("lagged")).collect();
            if lag_lines.is_empty() {
                return Err("expected a lag warning".to_string());
            }
            if !lag_lines.iter().any(|l| l.contains("missed=1")) {
                return Err(format!("expected the lost-entry count, got {lag_lines:?}"));
            }
            if let Some(leak) = lines.iter().find(|l| l.contains(PAYLOAD)) {
                return Err(format!("job payload leaked into logs: {leak}"));
            }
            Ok(())
        });
    }
}
