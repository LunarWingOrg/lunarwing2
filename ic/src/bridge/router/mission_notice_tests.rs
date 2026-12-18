//! BEK-1: exercise real gateway delivery and its durable destination together.

use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use tokio_stream::StreamExt;
use uuid::Uuid;

use crate::channels::web::GatewayChannel;
use crate::channels::web::sse::{CorrelatedEvent, SseManager};
use crate::channels::web::types::SseEvent;
use crate::channels::{Channel, ChannelManager, IncomingMessage, MessageStream, OutgoingResponse};
use crate::config::GatewayConfig;
use crate::db::Database;
use crate::error::ChannelError;
use crate::testing::{RecordingBroadcastChannel, StubChannel};

#[cfg(test)]
struct BeforeAcceptance {
    inner: Box<dyn Channel>,
    db: Arc<dyn Database>,
}

#[cfg(test)]
#[async_trait]
impl Channel for BeforeAcceptance {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn start(&self) -> Result<MessageStream, ChannelError> {
        self.inner.start().await
    }

    async fn respond(
        &self,
        msg: &IncomingMessage,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        self.inner.respond(msg, response).await
    }

    async fn health_check(&self) -> Result<(), ChannelError> {
        self.inner.health_check().await
    }

    async fn broadcast(
        &self,
        user_id: &str,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        let notice_id = Uuid::parse_str(response.metadata["notice_id"].as_str().unwrap()).unwrap();
        for channel in ["gateway", "weechat"] {
            let inbox = self
                .db
                .get_or_create_assistant_conversation(user_id, channel)
                .await
                .unwrap();
            assert!(
                self.db
                    .list_conversation_messages(inbox)
                    .await
                    .unwrap()
                    .iter()
                    .all(|row| row.id != notice_id),
                "notice must not be persisted before acceptance"
            );
        }
        self.inner.broadcast(user_id, response).await
    }
}

#[cfg(test)]
async fn notice_channels(
    db: &Arc<dyn Database>,
    reject_gateway: bool,
) -> (Arc<ChannelManager>, Arc<SseManager>) {
    let gateway = GatewayChannel::new(
        GatewayConfig {
            host: "127.0.0.1".into(),
            port: 0,
            auth_token: Some("notice-test-token".into()),
            mascot_enabled: false,
            ws_ping_interval_secs: 30,
            ws_idle_timeout_secs: 120,
        },
        "alice".into(),
    );
    let sse = Arc::clone(&gateway.state().sse);
    let gateway: Box<dyn Channel> = if reject_gateway {
        Box::new(StubChannel::new("gateway").0)
    } else {
        Box::new(gateway)
    };
    let manager = Arc::new(ChannelManager::new());
    for inner in [
        gateway,
        Box::new(RecordingBroadcastChannel::new("weechat").0),
    ] {
        manager
            .add(Box::new(BeforeAcceptance {
                inner,
                db: db.clone(),
            }))
            .await;
    }
    (manager, sse)
}

#[cfg(test)]
async fn assert_durable_delivery(
    db: &dyn Database,
    event: CorrelatedEvent,
    destination: Uuid,
    origin: lunarwing_engine::ThreadId,
) {
    assert_eq!(event.correlation, None);
    let SseEvent::Response {
        content,
        thread_id,
        conversation_id,
        notice_id,
        ..
    } = event.event
    else {
        panic!("expected response");
    };
    assert_eq!(thread_id, origin.to_string(), "preserve origin");
    assert_ne!(thread_id, destination.to_string());
    assert_eq!(conversation_id, Some(destination));
    let rows = db.list_conversation_messages(destination).await.unwrap();
    let row = rows
        .iter()
        .find(|row| Some(row.id) == notice_id)
        .expect("durable notice");
    assert_eq!(row.content, content);
    assert_eq!(row.role, crate::history::roles::MISSION_NOTICE_ROLE);
}

#[cfg(test)]
async fn assert_notice_destination(channels: &[&str], reject_gateway: bool) {
    let (db, _temp) = crate::testing::test_db().await;
    let (manager, sse) = notice_channels(&db, reject_gateway).await;
    let mut events = Box::pin(sse.subscribe_raw_correlated(Some("alice".into())).unwrap());
    let mut other_events = Box::pin(sse.subscribe_raw(Some("bob".into())).unwrap());
    let expected_channel = channels
        .iter()
        .find(|channel| **channel != "gateway" || !reject_gateway)
        .unwrap();
    let destination = db
        .get_or_create_assistant_conversation("alice", expected_channel)
        .await
        .unwrap();
    let unrelated = db
        .create_conversation("gateway", "alice", None)
        .await
        .unwrap();
    let other_owner = db
        .get_or_create_assistant_conversation("bob", "gateway")
        .await
        .unwrap();
    let hooks = Arc::new(crate::hooks::HookRegistry::new());
    for _ in 0..2 {
        let notif = lunarwing_engine::MissionNotification {
            mission_id: lunarwing_engine::MissionId::new(),
            mission_name: "daily-review".into(),
            thread_id: lunarwing_engine::ThreadId::new(),
            user_id: "alice".into(),
            notify_channels: channels.iter().map(|name| (*name).to_string()).collect(),
            response: Some("same notice".into()),
            is_error: false,
        };
        super::handle_mission_notification(&notif, &manager, &hooks, Some(&sse), Some(&db), None)
            .await;
        let event = events.next().now_or_never().flatten().expect("live notice");
        assert_durable_delivery(db.as_ref(), event, destination, notif.thread_id).await;
        assert!(events.next().now_or_never().is_none(), "duplicate web push");
    }
    assert_eq!(
        db.list_conversation_messages(destination)
            .await
            .unwrap()
            .len(),
        2
    );
    for id in [unrelated, other_owner] {
        assert!(db.list_conversation_messages(id).await.unwrap().is_empty());
    }
    for channel in ["gateway", "weechat"] {
        if channel != *expected_channel {
            let id = db
                .get_or_create_assistant_conversation("alice", channel)
                .await
                .unwrap();
            assert!(db.list_conversation_messages(id).await.unwrap().is_empty());
        }
    }
    assert!(
        other_events.next().now_or_never().is_none(),
        "notice crossed owners"
    );
}

#[tokio::test]
async fn mission_notice_gateway_destination_matches_history() {
    assert_notice_destination(&["gateway"], false).await;
}

#[tokio::test]
async fn mission_notice_external_destination_matches_history() {
    assert_notice_destination(&["weechat"], false).await;
}

#[tokio::test]
async fn mission_notice_uses_first_accepted_destination_in_both_channel_orders() {
    assert_notice_destination(&["gateway", "weechat"], false).await;
    assert_notice_destination(&["weechat", "gateway", "gateway"], false).await;
}

#[tokio::test]
async fn mission_notice_rejected_gateway_uses_accepted_external_destination() {
    assert_notice_destination(&["gateway", "weechat"], true).await;
    assert_notice_destination(&["weechat", "gateway"], true).await;
}

#[tokio::test]
async fn mission_notice_rejected_gateway_creates_no_live_or_durable_notice() {
    let (db, _temp) = crate::testing::test_db().await;
    let (manager, sse) = notice_channels(&db, true).await;
    let mut events = Box::pin(sse.subscribe_raw(Some("alice".into())).unwrap());
    let notif = lunarwing_engine::MissionNotification {
        mission_id: lunarwing_engine::MissionId::new(),
        mission_name: "daily-review".into(),
        thread_id: lunarwing_engine::ThreadId::new(),
        user_id: "alice".into(),
        notify_channels: vec!["gateway".into()],
        response: Some("rejected notice".into()),
        is_error: false,
    };
    super::handle_mission_notification(
        &notif,
        &manager,
        &Arc::new(crate::hooks::HookRegistry::new()),
        Some(&sse),
        Some(&db),
        None,
    )
    .await;
    assert!(events.next().now_or_never().is_none());
    let inbox = db
        .get_or_create_assistant_conversation("alice", "gateway")
        .await
        .unwrap();
    assert!(
        db.list_conversation_messages(inbox)
            .await
            .unwrap()
            .is_empty()
    );
}
