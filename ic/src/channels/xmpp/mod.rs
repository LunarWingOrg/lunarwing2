//! XMPP channel with OMEMO-aware inbound handling.
//!
//! Connects to an XMPP server via tokio-xmpp, listens for incoming messages,
//! and routes replies back over the same XMPP channel.
//!
//! Outbound messages accepted via the `queue_outbound*` path are persisted to
//! a durable on-disk spool before the enqueue ack and replayed on every
//! (re)bind, so restarts no longer silently lose acked messages (WI#277; see
//! the `spool` module).

mod config;
pub mod omemo;
mod spool;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use lru::LruCache;
use secrecy::ExposeSecret;
use tokio::sync::{RwLock, mpsc};
use uuid::Uuid;
use xmpp_parsers::caps::{self, Caps};
use xmpp_parsers::data_forms::{DataForm, DataFormType, Field, FieldType};
use xmpp_parsers::delay::Delay;
use xmpp_parsers::disco::{
    DiscoInfoQuery, DiscoInfoResult, DiscoItemsQuery, DiscoItemsResult, Identity,
};
use xmpp_parsers::eme::ExplicitMessageEncryption;
use xmpp_parsers::hashes::{Algo, Hash};
use xmpp_parsers::http_upload::{SlotRequest, SlotResult};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::legacy_omemo::{Bundle, Device, DeviceList, Encrypted};
use xmpp_parsers::message::MessageType;
use xmpp_parsers::muc::Muc;
use xmpp_parsers::muc::muc::History;
use xmpp_parsers::muc::user::{Affiliation as MucAffiliation, MucUser, Status as MucStatus};
use xmpp_parsers::oob::Oob;
use xmpp_parsers::presence::{Presence, Type as PresenceType};
use xmpp_parsers::pubsub::pubsub::{Item as PubSubItem, Items, PubSub, Publish, PublishOptions};
use xmpp_parsers::pubsub::{NodeName, PubSubPayload};
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};
use xmpp_parsers::{minidom::Element, ns};

use crate::channels::{
    AttachmentKind, Channel, IncomingAttachment, IncomingMessage, MessageStream, OutgoingResponse,
    StatusUpdate,
};
use crate::config::XmppConfig;
use crate::error::ChannelError;
use crate::pairing::PairingStore;
use omemo::{OmemoManager, RemoteDeviceBundle, pq};
use spool::{OutboundSpool, SpooledMessage};

use config::{bare_jid, is_jid_allowed, thread_id_from_jid};

const MAX_REPLY_TARGETS: usize = 10_000;
const OMEMO_SEND_TIMEOUT_SECS: u64 = 10;
const MUC_ADMIN_NS: &str = "http://jabber.org/protocol/muc#admin";
const OUTBOUND_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60 * 60);
const OOB_DOWNLOAD_TIMEOUT_SECS: u64 = 30;
const OOB_DNS_TIMEOUT_SECS: u64 = 5;
const OOB_EXTRACTION_TIMEOUT_SECS: u64 = 60;
const OOB_MAX_FILE_SIZE: u64 = 20 * 1024 * 1024;
/// Max OOB attachments processed from a single stanza (matches the WASM host's
/// per-message attachment cap). Bounds the download work a peer can trigger.
const MAX_OOB_ATTACHMENTS: usize = 10;
/// Max OOB file downloads run concurrently, so one slow URL can't serialize the
/// whole batch (and block the bridge's client event loop) for N * timeout.
const MAX_CONCURRENT_OOB_DOWNLOADS: usize = 4;
/// Pending inbound messages awaiting attachment extraction. One FIFO worker
/// preserves message order while bounding memory and task creation.
const INBOUND_ATTACHMENT_QUEUE_CAPACITY: usize = 16;
/// Bounded wait for the still-running client task to drain the memory-only
/// outbound queue during graceful shutdown (WI#270). Mirrors the coalesce
/// buffer flush: shutdown must not hang, but acked messages deserve a chance.
const OUTBOUND_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const OUTBOUND_DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Directory name (under `omemo_store_dir`) of the durable outbound spool
/// (WI#277). Deriving it from the existing per-instance data directory keeps
/// bridge and native deployments working with no new config surface.
const OUTBOUND_SPOOL_DIR_NAME: &str = "spool";

#[derive(Debug, Clone, Default)]
struct EncryptedRoomState {
    ready: bool,
    members_only: bool,
    non_anonymous: bool,
    members: HashSet<String>,
    occupant_real_jids: HashMap<String, String>,
    self_nick: Option<String>,
    last_error: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct MucEncryptionDiagnostics {
    pub encrypted_rooms_total: usize,
    pub encrypted_rooms_ready: usize,
    pub last_room_error: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct MucPresenceDiagnostics {
    pub rooms_with_presence: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct OutboundRateLimitDiagnostics {
    pub max_messages_per_hour: u32,
    pub messages_in_current_window: usize,
}

/// A file attachment to be uploaded via XEP-0363 (HTTP File Upload) and sent
/// as an out-of-band URL alongside the outbound message.
#[derive(Debug, Clone)]
pub struct OutboundAttachment {
    /// Original filename (e.g., "screenshot.png").
    pub filename: String,
    /// MIME type (e.g., "image/png").
    pub mime_type: String,
    /// Raw file bytes.
    pub data: Vec<u8>,
}

/// An outbound stanza queued from `respond()`/`broadcast()` into the client task.
#[derive(Debug)]
struct OutboundMessage {
    to: String,
    body: String,
    groupchat: bool,
    preferred_device_id: Option<u32>,
    /// Files to upload (XEP-0363) and deliver as OOB URLs after the text body.
    attachments: Vec<OutboundAttachment>,
    /// Durable spool record key (WI#277). `Some` for messages accepted through
    /// `queue_outbound*` (persisted before the ack); `None` for internal
    /// protocol sends (e.g. pairing prompts) that are not spooled.
    spool_key: Option<String>,
}

#[derive(Debug)]
struct InboundAttachmentJob {
    payloads: Vec<Element>,
    incoming: IncomingMessage,
    target_jid: String,
}

tokio::task_local! {
    static INBOUND_ATTACHMENT_TX: mpsc::Sender<InboundAttachmentJob>;
}

#[derive(Debug)]
struct OutboundRateLimiter {
    max_messages_per_hour: u32,
    sent_at: VecDeque<Instant>,
}

impl OutboundRateLimiter {
    fn new(max_messages_per_hour: u32) -> Self {
        Self {
            max_messages_per_hour,
            sent_at: VecDeque::new(),
        }
    }

    fn prune_expired(&mut self, now: Instant) {
        while self
            .sent_at
            .front()
            .is_some_and(|sent_at| now.duration_since(*sent_at) >= OUTBOUND_RATE_LIMIT_WINDOW)
        {
            self.sent_at.pop_front();
        }
    }

    fn try_acquire(&mut self) -> Result<(), u32> {
        if self.max_messages_per_hour == 0 {
            return Ok(());
        }

        let now = Instant::now();
        self.prune_expired(now);

        let limit = self.max_messages_per_hour as usize;
        if self.sent_at.len() >= limit {
            return Err(self.max_messages_per_hour);
        }

        self.sent_at.push_back(now);
        Ok(())
    }

    fn update(&mut self, max_messages_per_hour: u32, reset_counter: bool) {
        self.max_messages_per_hour = max_messages_per_hour;
        if reset_counter {
            self.sent_at.clear();
        } else {
            self.prune_expired(Instant::now());
        }
    }

    fn diagnostics(&mut self) -> OutboundRateLimitDiagnostics {
        self.prune_expired(Instant::now());
        OutboundRateLimitDiagnostics {
            max_messages_per_hour: self.max_messages_per_hour,
            messages_in_current_window: self.sent_at.len(),
        }
    }
}

pub struct XmppChannel {
    config: XmppConfig,
    reply_targets: Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: Arc<OmemoManager>,
    /// MUC participant tracking: room JID -> set of seen occupant resources.
    muc_participants: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    /// Sender half for outbound stanzas.
    outbound_tx: mpsc::Sender<OutboundMessage>,
    /// Outbound stanzas accepted into the queue but not yet processed by the
    /// client task (WI#270). Depth signal for the shutdown drain. Every
    /// message counted here also carries a durable spool record (WI#277), so
    /// an undrained queue at exit delays delivery until the next bind instead
    /// of losing it.
    outbound_pending: Arc<std::sync::atomic::AtomicUsize>,
    outbound_rate_limiter: Arc<tokio::sync::Mutex<OutboundRateLimiter>>,
    /// Receiver half taken by `start()` on the first call.
    outbound_rx: Arc<tokio::sync::Mutex<Option<mpsc::Receiver<OutboundMessage>>>>,
    /// Cached JID of the discovered XEP-0363 HTTP upload service (per-server,
    /// stable for the connection lifetime). `None` until first discovery.
    http_upload_service: Arc<RwLock<Option<String>>>,
    /// Whether the client currently holds a bound session (`Event::Online`).
    /// Health must reflect bridge connection failures instead of reporting
    /// unconditional success while retries spam the log.
    connected: Arc<std::sync::atomic::AtomicBool>,
    /// Durable outbound spool (WI#277). Every `queue_outbound*` message is
    /// persisted here before its ack and replayed on every (re)bind.
    spool: OutboundSpool,
}

impl XmppChannel {
    pub async fn new(config: XmppConfig) -> Result<Self, ChannelError> {
        let omemo = OmemoManager::new(&config)
            .await
            .map_err(|e| ChannelError::StartupFailed {
                name: "xmpp".into(),
                reason: format!("OMEMO init failed: {e}"),
            })?;

        let cap =
            NonZeroUsize::new(MAX_REPLY_TARGETS).ok_or_else(|| ChannelError::StartupFailed {
                name: "xmpp".into(),
                reason: "reply target cache capacity must be non-zero".into(),
            })?;
        let (outbound_tx, outbound_rx) = mpsc::channel::<OutboundMessage>(64);
        let outbound_rate_limiter = Arc::new(tokio::sync::Mutex::new(OutboundRateLimiter::new(
            config.max_messages_per_hour,
        )));

        // WI#277: the spool lives under the OMEMO store directory, which
        // already owns this deployment's per-instance persistence contract.
        // If the directory is unusable the channel must fail loudly here —
        // acking messages it cannot persist would reopen the WI#270 silent
        // restart-loss window.
        let spool = OutboundSpool::new(config.omemo_store_dir.join(OUTBOUND_SPOOL_DIR_NAME))
            .map_err(|e| ChannelError::StartupFailed {
                name: "xmpp".into(),
                reason: format!("outbound spool init failed: {e}"),
            })?;

        Ok(Self {
            config,
            reply_targets: Arc::new(RwLock::new(LruCache::new(cap))),
            omemo: Arc::new(omemo),
            muc_participants: Arc::new(RwLock::new(HashMap::new())),
            encrypted_room_states: Arc::new(RwLock::new(HashMap::new())),
            outbound_tx,
            outbound_pending: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            outbound_rate_limiter,
            outbound_rx: Arc::new(tokio::sync::Mutex::new(Some(outbound_rx))),
            http_upload_service: Arc::new(RwLock::new(None)),
            connected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            spool,
        })
    }

    async fn queue_outbound(
        &self,
        target_jid: String,
        body: String,
        groupchat: bool,
        preferred_device_id: Option<u32>,
    ) -> Result<(), ChannelError> {
        self.queue_outbound_with_attachments(
            target_jid,
            body,
            groupchat,
            preferred_device_id,
            Vec::new(),
        )
        .await
    }

    async fn queue_outbound_with_attachments(
        &self,
        target_jid: String,
        body: String,
        groupchat: bool,
        preferred_device_id: Option<u32>,
        attachments: Vec<OutboundAttachment>,
    ) -> Result<(), ChannelError> {
        tracing::debug!(
            to = %target_jid,
            len = body.len(),
            groupchat,
            attachments = attachments.len(),
            "XMPP queuing outbound message"
        );

        // WI#270: the outbound queue is memory-only, so anything accepted
        // while no session is bound is a stanza that can only be lost (or
        // delayed until reconnect drains it). Callers (the message tool ack)
        // treat acceptance as success, so refuse enqueue instead of accepting
        // into a doomed queue; replies race reconnect windows far less often
        // than proactive sends.
        if !self.connected.load(std::sync::atomic::Ordering::Acquire) {
            tracing::warn!(
                to = %target_jid,
                groupchat,
                "XMPP outbound message refused: no bound session (disconnected or reconnecting)"
            );
            return Err(ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: "XMPP is not connected (no bound session); message not queued".into(),
            });
        }

        if let Err(active_limit) = self.outbound_rate_limiter.lock().await.try_acquire() {
            tracing::warn!(
                to = %target_jid,
                groupchat,
                limit_per_hour = active_limit,
                "XMPP outbound message dropped by hourly rate limit"
            );
            return Err(ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: format!(
                    "outbound XMPP message rate limit exceeded ({} messages/hour)",
                    active_limit
                ),
            });
        }

        let mut message = OutboundMessage {
            to: target_jid,
            body,
            groupchat,
            preferred_device_id,
            attachments,
            spool_key: None,
        };

        // WI#277: persist BEFORE the mpsc handoff — once `send` succeeds the
        // caller is acked, so the record must already be durable. If the
        // spool write fails, refuse the ack (same honesty rule as the
        // connected gate above) rather than queue a message we could lose.
        let spool_key = self.spool.persist(&message).map_err(|e| {
            tracing::warn!(
                error = %e,
                "XMPP outbound spool write failed; message not queued"
            );
            ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: format!("outbound spool write failed; message not queued: {e}"),
            }
        })?;
        message.spool_key = Some(spool_key.clone());

        // Reserve the pending slot BEFORE enqueue: the client task may
        // receive and finish this message before `send` returns, and its
        // decrement must never race ahead of the matching increment
        // (a send-then-increment order could transiently wrap the counter).
        self.outbound_pending
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if let Err(_dropped) = self.outbound_tx.send(message).await {
            self.outbound_pending
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            // The caller was never acked, so the record must not be
            // resurrected by a spool replay after a restart.
            self.spool.discard(&spool_key);
            return Err(ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: "outbound channel closed (client task exited)".into(),
            });
        }
        Ok(())
    }

    /// Send a proactive message with file attachments to a target JID.
    ///
    /// Each attachment is uploaded via XEP-0363 (HTTP File Upload) by the client
    /// task and delivered as an out-of-band URL. Mirrors [`Channel::broadcast`]'s
    /// groupchat-vs-DM resolution. Used by the standalone XMPP bridge, which holds
    /// a concrete `XmppChannel` rather than a `dyn Channel`.
    pub async fn broadcast_with_attachments(
        &self,
        user_id: &str,
        content: String,
        metadata: &serde_json::Value,
        attachments: Vec<OutboundAttachment>,
    ) -> Result<(), ChannelError> {
        let groupchat = metadata
            .get("xmpp_room")
            .and_then(|value| value.as_str())
            .is_some_and(|room| room == user_id)
            || metadata.get("xmpp_type").and_then(|value| value.as_str()) == Some("groupchat")
            || self.known_room_target(user_id).await;

        self.queue_outbound_with_attachments(
            user_id.to_string(),
            content,
            groupchat,
            xmpp_sender_device_id_from_metadata(metadata),
            attachments,
        )
        .await
    }

    async fn known_room_target(&self, target_jid: &str) -> bool {
        if self
            .config
            .allow_rooms
            .iter()
            .any(|room| room != "*" && room.eq_ignore_ascii_case(target_jid))
        {
            return true;
        }

        self.muc_participants.read().await.contains_key(target_jid)
    }

    pub async fn omemo_diagnostics(&self) -> omemo::OmemoDiagnostics {
        self.omemo.diagnostics().await
    }

    pub async fn muc_encryption_diagnostics(&self) -> MucEncryptionDiagnostics {
        let states = self.encrypted_room_states.read().await;
        let encrypted_rooms_total = self.config.encrypted_rooms.len();
        let encrypted_rooms_ready = self
            .config
            .encrypted_rooms
            .iter()
            .filter(|room| states.get(room.as_str()).is_some_and(|state| state.ready))
            .count();
        let last_room_error = self
            .config
            .encrypted_rooms
            .iter()
            .filter_map(|room| {
                states
                    .get(room.as_str())
                    .and_then(|state| state.last_error.clone())
            })
            .next_back();

        MucEncryptionDiagnostics {
            encrypted_rooms_total,
            encrypted_rooms_ready,
            last_room_error,
        }
    }

    pub async fn muc_presence_diagnostics(&self) -> MucPresenceDiagnostics {
        let participants = self.muc_participants.read().await;
        let mut rooms_with_presence = participants
            .iter()
            .filter(|(_, occupants)| !occupants.is_empty())
            .map(|(room, _)| room.clone())
            .collect::<Vec<_>>();
        rooms_with_presence.sort();

        MucPresenceDiagnostics {
            rooms_with_presence,
        }
    }

    pub async fn outbound_rate_limit_diagnostics(&self) -> OutboundRateLimitDiagnostics {
        self.outbound_rate_limiter.lock().await.diagnostics()
    }

    pub async fn set_outbound_rate_limit(
        &self,
        max_messages_per_hour: u32,
        reset_counter: bool,
    ) -> OutboundRateLimitDiagnostics {
        let mut limiter = self.outbound_rate_limiter.lock().await;
        limiter.update(max_messages_per_hour, reset_counter);
        limiter.diagnostics()
    }
}

struct XmppConnectionGuard(Arc<std::sync::atomic::AtomicBool>);

impl Drop for XmppConnectionGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Decrements the outbound pending counter when the client task finishes
/// with a queued message (WI#270). The shutdown drain waits on that counter;
/// anything still pending at process exit keeps its durable spool record
/// (WI#277) and is replayed on the next bind.
struct OutboundPendingSlot(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for OutboundPendingSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

fn room_requires_encryption(config: &XmppConfig, room_jid: &str) -> bool {
    is_jid_allowed(room_jid, &config.encrypted_rooms)
}

/// XEP-0115 entity-caps node URI identifying this client application.
const CAPS_NODE: &str = "https://lunarwing.chat";

/// Service-discovery (XEP-0030) identity and feature set this client advertises.
///
/// Used both to answer incoming `disco#info` queries and to derive the XEP-0115
/// caps hash sent in presence, so the advertised hash always matches the
/// response (an XEP-0115 requirement).
///
/// The OMEMO features come from [`pq::advertised_omemo_features`], which is
/// derived from the same namespace list the receive path routes on. That is
/// the discovery half of G3 in `docs/plans/OMEMO_PQ_EXTENSION_PLAN.md`: a peer
/// can now read what this daemon supports, and the answer is only ever a
/// namespace this daemon can actually process. No post-quantum capability is
/// published, because none exists.
fn lunarwing_disco_info() -> DiscoInfoResult {
    let mut features: Vec<String> = [
        ns::DISCO_INFO.to_string(),
        ns::OOB.to_string(),
        ns::PING.to_string(),
    ]
    .into_iter()
    .collect();
    features.extend(pq::advertised_omemo_features());

    DiscoInfoResult {
        node: None,
        identities: vec![Identity::new("client", "bot", "", "LunarWing")],
        features: features.into_iter().collect(),
        extensions: vec![],
    }
}

fn build_initial_presence() -> Presence {
    let presence = Presence::available();
    // Advertise capabilities (XEP-0115) so peers can discover what this client
    // supports. The ver hash is derived from the same disco#info we answer with.
    match advertised_caps_hash() {
        Some(hash) => presence.with_payloads(vec![Caps::new(CAPS_NODE, hash).into()]),
        None => {
            tracing::warn!("XMPP caps hash computation failed; presence sent without caps");
            presence
        }
    }
}

/// The `ver` hash of the disco#info this client advertises, or `None` when the
/// hash cannot be computed (in which case no caps element is published and no
/// caps node can be answered for).
fn advertised_caps_hash() -> Option<Hash> {
    match caps::hash_caps(&caps::compute_disco(&lunarwing_disco_info()), Algo::Sha_1) {
        Ok(hash) => Some(hash),
        Err(e) => {
            tracing::warn!("XMPP caps hash computation failed: {e}");
            None
        }
    }
}

/// The XEP-0115 node this client currently advertises in presence, i.e.
/// `CAPS_NODE#<base64 ver>`, or `None` while no caps element is published.
///
/// This is the only node this entity can answer `disco#info` for (XEP-0030
/// §3.2), so it is derived from the same presence payload rather than
/// hardcoded: a reply only ever mirrors a node a peer could have read from us.
fn advertised_caps_node() -> Option<String> {
    advertised_caps_hash().map(|hash| format!("{CAPS_NODE}#{}", hash.to_base64()))
}

/// Whether a `disco#info` query node names the capabilities we currently
/// advertise.
///
/// `None` means the request carried no node at all, which XEP-0030 answers with
/// a node-less result. Any node we do not advertise is a different item and is
/// never answered with this entity's identity and features.
fn requested_node_is_advertised(node: Option<&str>) -> bool {
    match node {
        None => true,
        Some(requested) => advertised_caps_node().is_some_and(|ours| ours == requested),
    }
}

fn default_muc_nick(bound_jid: &xmpp_parsers::jid::Jid) -> String {
    if let Some(resource) = bound_jid.resource() {
        return resource.to_string();
    }
    if let Some(node) = bound_jid.node() {
        return node.to_string();
    }
    "lunarwing".to_string()
}

fn build_muc_join_presence(
    room_jid: &str,
    nick: &str,
    history_max_stanzas: u32,
) -> Result<Presence, xmpp_parsers::jid::Error> {
    let room: xmpp_parsers::jid::BareJid = room_jid.parse()?;
    let occupant = room.with_resource_str(nick)?;
    Ok(Presence::available()
        .with_to(occupant)
        .with_payload(Muc::new().with_history(History::new().with_maxstanzas(history_max_stanzas))))
}

fn build_muc_affiliation_query(affiliation: &str) -> Result<Element, ChannelError> {
    format!("<query xmlns='{MUC_ADMIN_NS}'><item affiliation='{affiliation}'/></query>")
        .parse::<Element>()
        .map_err(|err| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("failed to build MUC affiliation query: {err}"),
        })
}

fn parse_muc_affiliation_jids(payload: Element) -> Result<Vec<String>, ChannelError> {
    if payload.name() != "query" || payload.ns() != MUC_ADMIN_NS {
        return Err(ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!(
                "unexpected MUC affiliation payload: {{{}}}{}",
                payload.ns(),
                payload.name()
            ),
        });
    }

    let mut jids = Vec::new();
    for item in payload.children() {
        if item.name() != "item" || item.ns() != MUC_ADMIN_NS {
            continue;
        }
        let Some(jid) = item.attr("jid") else {
            continue;
        };
        let bare = bare_jid(jid).trim();
        if !bare.is_empty()
            && !jids
                .iter()
                .any(|value: &String| value.eq_ignore_ascii_case(bare))
        {
            jids.push(bare.to_string());
        }
    }

    Ok(jids)
}

async fn record_encrypted_room_error(
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    room_jid: &str,
    error: impl Into<String>,
) {
    let mut states = encrypted_room_states.write().await;
    let state = states
        .entry(room_jid.to_string())
        .or_insert_with(EncryptedRoomState::default);
    state.ready = false;
    state.last_error = Some(error.into());
}

#[allow(clippy::too_many_arguments)]
async fn fetch_room_capabilities(
    client: &mut tokio_xmpp::Client,
    room_jid: &str,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<(bool, bool), ChannelError> {
    let room =
        room_jid
            .parse::<xmpp_parsers::jid::Jid>()
            .map_err(|e| ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: format!("invalid XMPP room JID '{}': {e}", room_jid),
            })?;
    let payload = send_iq_request(
        client,
        Some(room),
        tokio_xmpp::IqRequest::Get(DiscoInfoQuery { node: None }.into()),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?
    .ok_or_else(|| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("room {} returned empty disco#info payload", room_jid),
    })?;
    let disco = DiscoInfoResult::try_from(payload).map_err(|e| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("failed to parse room disco#info payload: {e}"),
    })?;
    let features: HashSet<String> = disco.features.into_iter().collect();
    Ok((
        features.contains("muc_nonanonymous"),
        features.contains("muc_membersonly"),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_room_affiliation_jids(
    client: &mut tokio_xmpp::Client,
    room_jid: &str,
    affiliation: &str,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<Vec<String>, ChannelError> {
    let room =
        room_jid
            .parse::<xmpp_parsers::jid::Jid>()
            .map_err(|e| ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: format!("invalid XMPP room JID '{}': {e}", room_jid),
            })?;
    let payload = send_iq_request(
        client,
        Some(room),
        tokio_xmpp::IqRequest::Get(build_muc_affiliation_query(affiliation)?),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;
    match payload {
        Some(payload) => parse_muc_affiliation_jids(payload),
        None => Ok(Vec::new()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn refresh_encrypted_room_state(
    client: &mut tokio_xmpp::Client,
    room_jid: &str,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<(), ChannelError> {
    let (non_anonymous, members_only) = fetch_room_capabilities(
        client,
        room_jid,
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;

    if !non_anonymous {
        let reason = format!("encrypted room {room_jid} is not non-anonymous");
        record_encrypted_room_error(encrypted_room_states, room_jid, reason.clone()).await;
        return Err(ChannelError::SendFailed {
            name: "xmpp".into(),
            reason,
        });
    }
    if !members_only {
        let reason = format!("encrypted room {room_jid} is not members-only");
        record_encrypted_room_error(encrypted_room_states, room_jid, reason.clone()).await;
        return Err(ChannelError::SendFailed {
            name: "xmpp".into(),
            reason,
        });
    }

    let mut members = HashSet::new();
    for affiliation in ["member", "admin", "owner"] {
        for jid in fetch_room_affiliation_jids(
            client,
            room_jid,
            affiliation,
            tx,
            config,
            reply_targets,
            omemo,
            muc_participants,
            encrypted_room_states,
            pairing_store,
            outbound_tx,
        )
        .await?
        {
            members.insert(jid);
        }
    }
    members.insert(bare_jid(&config.jid).to_string());

    let mut states = encrypted_room_states.write().await;
    let state = states
        .entry(room_jid.to_string())
        .or_insert_with(EncryptedRoomState::default);
    state.ready = true;
    state.non_anonymous = non_anonymous;
    state.members_only = members_only;
    state.members = members;
    state.last_error = None;
    Ok(())
}

async fn join_configured_rooms(
    client: &mut tokio_xmpp::Client,
    config: &XmppConfig,
    bound_jid: &xmpp_parsers::jid::Jid,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
) {
    let nick = default_muc_nick(bound_jid);
    for room in &config.allow_rooms {
        if room == "*" {
            continue;
        }

        match build_muc_join_presence(room, &nick, config.muc_history_max_stanzas) {
            Ok(presence) => {
                if let Err(err) = client
                    .send_stanza(tokio_xmpp::Stanza::Presence(presence))
                    .await
                {
                    tracing::warn!(room = %room, error = %err, "XMPP room join failed");
                    continue;
                }
                muc_participants
                    .write()
                    .await
                    .entry(room.clone())
                    .or_insert_with(HashSet::new);
                encrypted_room_states
                    .write()
                    .await
                    .entry(room.clone())
                    .or_insert_with(EncryptedRoomState::default)
                    .self_nick = Some(nick.clone());
                tracing::info!(room = %room, nick = %nick, "XMPP room join requested");
            }
            Err(err) => {
                tracing::warn!(room = %room, error = %err, "Invalid XMPP room JID for join");
            }
        }
    }
}

fn build_plaintext_dm_stanza(
    to_jid: xmpp_parsers::jid::Jid,
    body: String,
) -> xmpp_parsers::message::Message {
    xmpp_parsers::message::Message::chat(to_jid)
        .with_body(xmpp_parsers::message::Lang::from(""), body)
}

fn session_only_remote_bundle(jid: &str, device_id: u32) -> RemoteDeviceBundle {
    RemoteDeviceBundle {
        jid: jid.to_string(),
        device_id,
        bundle: Bundle {
            signed_pre_key_public: None,
            signed_pre_key_signature: None,
            identity_key: None,
            prekeys: None,
        },
    }
}

/// Whether the OMEMO KEX policy forbids substituting a plaintext DM.
///
/// A plaintext DM is not a classical session — it is no session at all — so
/// `hybrid-required` must refuse it even when the channel's
/// `allow_plaintext_fallback` would allow it. The send-path fallback sites run
/// *before* `OmemoManager::encrypt`, so they never reach its G4 classification;
/// without this check a fail-closed policy could still emit cleartext.
fn kex_policy_refuses_plaintext_fallback(
    policy: pq::OmemoKexPolicy,
    target_bare: &str,
    phase: &str,
) -> bool {
    if policy.permits_plaintext_fallback() {
        return false;
    }

    tracing::error!(
        target = %target_bare,
        phase,
        policy = %policy,
        "XMPP plaintext DM fallback refused by the OMEMO KEX policy"
    );
    true
}

/// Whether the OMEMO KEX policy forbids accepting an inbound stanza that
/// claimed encryption but failed to decrypt or parse.
///
/// This is the receive-side counterpart to
/// [`kex_policy_refuses_plaintext_fallback`], and it is a separate decision.
/// The send-path gate governs what this daemon *emits*; this one governs what
/// it *accepts*. A stanza carrying an `<encrypted>` payload that cannot be
/// decrypted is not a plaintext message that happened to arrive in the clear —
/// it is a negotiation this daemon attempted and lost, and G4's own rule says a
/// failed negotiation must never be silently reinterpreted as success.
/// Delivering the stanza body under `hybrid-required` would let a MITM or a
/// compromised peer device choose the content the agent acts on, which is the
/// downgrade the send-path gate already refuses to produce.
///
/// Two inbound shapes must not be conflated, because only one reaches here. An
/// **admitted ordinary plaintext DM** — a stanza that never claimed OMEMO — is
/// not a negotiation this daemon performed; its `<body>` is read directly and
/// neither this gate nor `allow_plaintext_fallback` is consulted. This gate
/// covers only **fallback after an encrypted payload fails**, and there the
/// channel setting and the KEX policy both apply, and both must permit it.
fn kex_policy_refuses_failed_negotiation_fallback(
    policy: pq::OmemoKexPolicy,
    sender_bare: &str,
    phase: &str,
) -> bool {
    if policy.permits_failed_negotiation_fallback() {
        return false;
    }

    tracing::error!(
        from = %sender_bare,
        phase,
        policy = %policy,
        "XMPP inbound OMEMO failure fallback refused by the OMEMO KEX policy"
    );
    true
}

/// The plaintext body to deliver when an inbound `<encrypted>` payload failed.
///
/// Returns `None` when the fallback is refused, so the caller drops the stanza.
/// Two independent settings can refuse it: the channel's
/// `allow_plaintext_fallback`, and the OMEMO key-establishment policy via
/// [`kex_policy_refuses_failed_negotiation_fallback`]. The `encrypted_room`
/// refusal is deliberately not repeated here — that branch already returns
/// before any fallback is considered.
fn receive_plaintext_fallback_body(
    config: &XmppConfig,
    msg: &xmpp_parsers::message::Message,
    sender_bare: &str,
    phase: &str,
    policy: pq::OmemoKexPolicy,
) -> Option<String> {
    if !config.allow_plaintext_fallback {
        return None;
    }

    if kex_policy_refuses_failed_negotiation_fallback(policy, sender_bare, phase) {
        return None;
    }

    Some(extract_body_from_message(msg).unwrap_or_default())
}

/// Build the plaintext DM stanza that stands in for a failed OMEMO lookup.
///
/// Returns `None` when the fallback is refused, so the caller keeps the
/// original error. Two independent settings can refuse it: the channel's
/// `allow_plaintext_fallback`, and the OMEMO key-establishment policy.
fn maybe_fallback_plaintext_dm(
    config: &XmppConfig,
    to_jid: &xmpp_parsers::jid::Jid,
    body: &str,
    target_bare: &str,
    phase: &str,
    err: &ChannelError,
    policy: pq::OmemoKexPolicy,
) -> Option<xmpp_parsers::message::Message> {
    if !config.allow_plaintext_fallback {
        return None;
    }

    if kex_policy_refuses_plaintext_fallback(policy, target_bare, phase) {
        return None;
    }

    tracing::warn!(
        target = %target_bare,
        phase,
        error = %err,
        "XMPP OMEMO lookup failed, falling back to plaintext DM"
    );
    Some(build_plaintext_dm_stanza(to_jid.clone(), body.to_string()))
}

/// Decide the send when the recipient device list came back empty.
///
/// This is a fifth send-path site that never calls `OmemoManager::encrypt`:
/// with no recipient devices there is nothing to encrypt to, so the G4
/// classification at `encrypt` never runs. It is a *distinct* branch from the
/// lookup-failure sites above — those call [`maybe_fallback_plaintext_dm`] with
/// the error they already have, while this one has no error and must build its
/// own — so it is a separate function that both settings can refuse:
///
/// - the channel's `allow_plaintext_fallback`, and
/// - the OMEMO KEX policy, via [`kex_policy_refuses_plaintext_fallback`] under
///   the `no_recipients` phase.
///
/// Passing `no_recipients` to [`maybe_fallback_plaintext_dm`] from a test would
/// not exercise this branch, which is why it is testable on its own.
fn no_recipients_plaintext_dm(
    config: &XmppConfig,
    to_jid: xmpp_parsers::jid::Jid,
    body: String,
    target_bare: &str,
    policy: pq::OmemoKexPolicy,
) -> Result<Option<xmpp_parsers::message::Message>, ChannelError> {
    if config.allow_plaintext_fallback
        && !kex_policy_refuses_plaintext_fallback(policy, target_bare, "no_recipients")
    {
        return Ok(Some(build_plaintext_dm_stanza(to_jid, body)));
    }

    Err(ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("no OMEMO recipient devices available for {target_bare}"),
    })
}

fn is_sender_allowed_with_pairing(
    config: &XmppConfig,
    sender_bare: &str,
    pairing_store: &PairingStore,
) -> bool {
    if is_jid_allowed(sender_bare, &config.allow_from) {
        return true;
    }

    pairing_store
        .read_allow_from("xmpp")
        .map(|allowed| {
            allowed
                .iter()
                .any(|entry| entry == "*" || entry == sender_bare)
        })
        .unwrap_or(false)
}

async fn handle_pairing_request(
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
    sender_bare: &str,
) -> Result<(), ChannelError> {
    let meta = serde_json::json!({
        "sender": sender_bare,
    });

    let result = pairing_store
        .upsert_request("xmpp", sender_bare, Some(meta))
        .map_err(|e| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("failed to create pairing request: {e}"),
        })?;

    // WI#1170: the code is never a field of a diagnostic event. It is eight
    // bytes, under the log scrubber's 12-byte literal-match floor, so every
    // sink (stderr, the sandbox-visible copy, the SSE stream and its history)
    // carried it verbatim — and this event fires before the `created` check,
    // so a repeat request re-emitted the stored code. A log reader does not
    // need the authorization of the operator who approves pairing. The code
    // reaches the sender through the pairing reply and the operator through
    // `lunarwing pairing list xmpp`.
    tracing::info!(
        sender = %sender_bare,
        created = result.created,
        "XMPP pairing request upserted"
    );

    if result.created {
        outbound_tx
            .try_send(OutboundMessage {
                to: sender_bare.to_string(),
                body: format!(
                    "To pair with this bot, run: `lunarwing pairing approve xmpp {}`",
                    result.code
                ),
                groupchat: false,
                preferred_device_id: None,
                attachments: Vec::new(),
                // Pairing prompts are ephemeral protocol traffic, not acked
                // caller sends — deliberately not spooled (WI#277).
                spool_key: None,
            })
            .map_err(|e| ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: format!("failed to enqueue pairing reply: {e}"),
            })?;
    }

    Ok(())
}

#[async_trait]
impl Channel for XmppChannel {
    fn name(&self) -> &str {
        "xmpp"
    }

    async fn start(&self) -> Result<MessageStream, ChannelError> {
        let jid_str = self.config.jid.clone();
        let password = self.config.password.expose_secret().to_string();

        let jid: xmpp_parsers::jid::Jid =
            jid_str
                .parse()
                .map_err(|e: xmpp_parsers::jid::Error| ChannelError::StartupFailed {
                    name: "xmpp".into(),
                    reason: format!("invalid JID '{}': {e}", jid_str),
                })?;

        let mut client = tokio_xmpp::Client::new(jid, password);
        let (tx, rx) = tokio::sync::mpsc::channel::<IncomingMessage>(64);

        let mut outbound_rx =
            self.outbound_rx
                .lock()
                .await
                .take()
                .ok_or_else(|| ChannelError::StartupFailed {
                    name: "xmpp".into(),
                    reason: "XmppChannel::start() called more than once".into(),
                })?;

        let config = self.config.clone();
        let reply_targets = Arc::clone(&self.reply_targets);
        let omemo = Arc::clone(&self.omemo);
        let muc_participants = Arc::clone(&self.muc_participants);
        let encrypted_room_states = Arc::clone(&self.encrypted_room_states);
        let outbound_tx = self.outbound_tx.clone();
        let outbound_pending = Arc::clone(&self.outbound_pending);
        let http_upload_service = Arc::clone(&self.http_upload_service);
        let connected = Arc::clone(&self.connected);
        let spool = self.spool.clone();
        let pairing_store = PairingStore::new();
        let (inbound_attachment_tx, inbound_attachment_rx) =
            mpsc::channel(INBOUND_ATTACHMENT_QUEUE_CAPACITY);
        let inbound_worker = tokio::spawn(run_inbound_attachment_worker(
            inbound_attachment_rx,
            tx.clone(),
            Arc::clone(&reply_targets),
        ));

        tokio::spawn(INBOUND_ATTACHMENT_TX.scope(inbound_attachment_tx.clone(), async move {
            let _connection_guard = XmppConnectionGuard(Arc::clone(&connected));
            loop {
                tokio::select! {
                    event = client.next() => {
                        match event {
                            Some(tokio_xmpp::Event::Online { bound_jid, .. }) => {
                                tracing::info!(jid = %bound_jid, "XMPP connected");
                                connected.store(true, std::sync::atomic::Ordering::Release);
                                if let Err(err) = client
                                    .send_stanza(tokio_xmpp::Stanza::Presence(build_initial_presence()))
                                    .await
                                {
                                    tracing::warn!("XMPP initial presence send failed: {err}");
                                }
                                join_configured_rooms(
                                    &mut client,
                                    &config,
                                    &bound_jid,
                                    &muc_participants,
                                    &encrypted_room_states,
                                )
                                .await;
                                for room in &config.encrypted_rooms {
                                    if let Err(err) = refresh_encrypted_room_state(
                                        &mut client,
                                        room,
                                        &tx,
                                        &config,
                                        &reply_targets,
                                        &omemo,
                                        &muc_participants,
                                        &encrypted_room_states,
                                        &pairing_store,
                                        &outbound_tx,
                                    )
                                    .await
                                    {
                                        tracing::warn!(room = %room, error = %err, "XMPP encrypted room initialization failed");
                                    }
                                }
                                tracing::debug!("XMPP OMEMO device_id={}", omemo.device_id().await);
                                if let Err(err) = publish_omemo_state(
                                    &mut client,
                                    &tx,
                                    &config,
                                    &reply_targets,
                                    &omemo,
                                    &muc_participants,
                                    &encrypted_room_states,
                                    &pairing_store,
                                    &outbound_tx,
                                )
                                .await
                                {
                                    omemo.record_error(err.to_string()).await;
                                    tracing::warn!("XMPP OMEMO publish failed: {err}");
                                }
                                // WI#277: replay anything a previous process
                                // (or a pre-reconnect queue) acked but never
                                // sent. Runs after room joins and the OMEMO
                                // publish so encrypted sends see fresh state.
                                drain_outbound_spool(
                                    &mut client,
                                    &spool,
                                    &tx,
                                    &config,
                                    &reply_targets,
                                    &omemo,
                                    &muc_participants,
                                    &encrypted_room_states,
                                    &pairing_store,
                                    &outbound_tx,
                                    &http_upload_service,
                                    &outbound_pending,
                                )
                                .await;
                            }
                            Some(tokio_xmpp::Event::Stanza(stanza)) => {
                                if let Err(e) = process_stanza(
                                    &mut client,
                                    stanza,
                                    &tx,
                                    &config,
                                    &reply_targets,
                                    &omemo,
                                    &muc_participants,
                                    &encrypted_room_states,
                                    &pairing_store,
                                    &outbound_tx,
                                )
                                .await
                                {
                                    tracing::warn!("XMPP stanza processing error: {e}");
                                }
                            }
                            Some(tokio_xmpp::Event::Disconnected(reason)) => {
                                tracing::warn!("XMPP disconnected: {:?}", reason);
                                connected.store(false, std::sync::atomic::Ordering::Release);
                                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                                let jid_str2 = config.jid.clone();
                                let password2 = config.password.expose_secret().to_string();
                                match jid_str2.parse::<xmpp_parsers::jid::Jid>() {
                                    Ok(jid2) => {
                                        client = tokio_xmpp::Client::new(jid2, password2);
                                    }
                                    Err(e) => {
                                        tracing::error!("XMPP reconnect failed (bad JID): {e}");
                                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                                    }
                                }
                            }
                            None => {
                                tracing::warn!("XMPP stream ended");
                                connected.store(false, std::sync::atomic::Ordering::Release);
                                break;
                            }
                        }
                    }

                    outbound = outbound_rx.recv() => {
                        match outbound {
                            Some(msg) => {
                                // Mark this queue slot processed no matter how
                                // delivery goes: the shutdown drain only waits
                                // for messages the client task still owns.
                                let pending_slot = OutboundPendingSlot(Arc::clone(&outbound_pending));
                                // WI#277: claim the spool record before
                                // sending. If a spool replay (or an earlier
                                // attempt) already owns the record, this
                                // in-memory copy is the duplicate and must
                                // not send. Unspooled internal messages
                                // (pairing prompts) have no record to claim.
                                let claimed = match msg.spool_key.as_deref() {
                                    Some(key) => match spool.claim(key) {
                                        Ok(Some(claimed)) => Some(claimed),
                                        Ok(None) => {
                                            tracing::debug!(key, "XMPP outbound message already handled via spool; skipping duplicate");
                                            None
                                        }
                                        Err(err) => {
                                            tracing::warn!(key, error = %err, "XMPP spool claim failed; message remains spooled for replay");
                                            None
                                        }
                                    },
                                    None => None,
                                };
                                if msg.spool_key.is_none() || claimed.is_some() {
                                    let disposition = process_outbound_message(
                                        &mut client,
                                        &msg,
                                        &tx,
                                        &config,
                                        &reply_targets,
                                        &omemo,
                                        &muc_participants,
                                        &encrypted_room_states,
                                        &pairing_store,
                                        &outbound_tx,
                                        &http_upload_service,
                                    )
                                    .await;
                                    if let Some(claimed) = claimed {
                                        resolve_spool_outcome(&spool, &claimed, disposition);
                                    }
                                }
                                drop(pending_slot);
                            }
                            None => {
                                tracing::debug!("XMPP outbound channel closed, stopping task");
                                break;
                            }
                        }
                    }
                }
            }

            drop(inbound_attachment_tx);
            inbound_worker.abort();
            if let Err(error) = inbound_worker.await
                && !error.is_cancelled()
            {
                tracing::warn!(%error, "XMPP inbound attachment worker failed");
            }
        }));

        Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
    }

    async fn respond(
        &self,
        msg: &IncomingMessage,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        let target_jid = {
            let targets = self.reply_targets.read().await;
            targets.peek(&msg.id).cloned()
        }
        .or_else(|| xmpp_target_from_metadata(&msg.metadata))
        .ok_or_else(|| ChannelError::MissingRoutingTarget {
            name: "xmpp".into(),
            reason: format!("no routing target for message {}", msg.id),
        })?;

        let groupchat = metadata_is_groupchat(&msg.metadata);
        let preferred_device_id = xmpp_sender_device_id_from_metadata(&msg.metadata);

        // Coalescing for coordination channels happens at the agent's
        // outbound boundary (crate::agent deliver path, ISSUE-002) — the
        // channel itself always sends immediately.
        self.queue_outbound(
            target_jid,
            response.content.clone(),
            groupchat,
            preferred_device_id,
        )
        .await
    }

    async fn send_status(
        &self,
        status: StatusUpdate,
        metadata: &serde_json::Value,
    ) -> Result<(), ChannelError> {
        // Approval responses are currently scoped only to the thread, so
        // surfacing approval prompts in shared rooms would let anyone in the
        // room answer "yes" or "no". Keep status delivery DM-only for now.
        if metadata_is_groupchat(metadata) {
            return Ok(());
        }

        let Some(target_jid) = xmpp_target_from_metadata(metadata) else {
            return Ok(());
        };

        let text = match status {
            StatusUpdate::ApprovalNeeded {
                request_id,
                tool_name,
                parameters,
                allow_always,
                ..
            } => {
                let params_json = serde_json::to_string_pretty(&parameters)
                    .unwrap_or_else(|_| parameters.to_string());
                let always_line = if allow_always {
                    format!(
                        "\nReply with `always` or `a` to approve and auto-approve future {} requests.",
                        tool_name
                    )
                } else {
                    String::new()
                };
                Some(format!(
                    "Approval required for `{}`.\nRequest ID: `{}`\nParameters:\n{}\nReply with `yes`/`y` to approve or `no`/`n` to deny.{}",
                    tool_name, request_id, params_json, always_line
                ))
            }
            StatusUpdate::AuthRequired {
                extension_name,
                instructions,
                auth_url,
                setup_url,
            } => {
                let mut msg = format!("Authentication required for `{}`.", extension_name);
                if let Some(instructions) = instructions.filter(|value| !value.is_empty()) {
                    msg.push_str(&format!("\n{}", instructions));
                }
                if let Some(auth_url) = auth_url {
                    msg.push_str(&format!("\nAuth URL: {}", auth_url));
                }
                if let Some(setup_url) = setup_url {
                    msg.push_str(&format!("\nSetup URL: {}", setup_url));
                }
                Some(msg)
            }
            StatusUpdate::AuthCompleted {
                extension_name,
                success,
                message,
            } => {
                let mut msg = format!(
                    "Authentication {} for `{}`.",
                    if success { "completed" } else { "failed" },
                    extension_name
                );
                if !message.is_empty() {
                    msg.push_str(&format!("\n{}", message));
                }
                Some(msg)
            }
            StatusUpdate::Status(message) => {
                let normalized = message.trim();
                if normalized.eq_ignore_ascii_case("done")
                    || normalized.eq_ignore_ascii_case("awaiting approval")
                    || normalized.eq_ignore_ascii_case("rejected")
                {
                    None
                } else {
                    Some(message)
                }
            }
            StatusUpdate::ExternalWaiting { gate_name } => {
                Some(StatusUpdate::external_waiting_message(&gate_name))
            }
            _ => None,
        };

        if let Some(text) = text {
            self.queue_outbound(
                target_jid,
                text,
                false,
                xmpp_sender_device_id_from_metadata(metadata),
            )
            .await?;
        }

        Ok(())
    }

    async fn broadcast(
        &self,
        user_id: &str,
        response: OutgoingResponse,
    ) -> Result<(), ChannelError> {
        let groupchat = response
            .metadata
            .get("xmpp_room")
            .and_then(|value| value.as_str())
            .is_some_and(|room| room == user_id)
            || response
                .metadata
                .get("xmpp_type")
                .and_then(|value| value.as_str())
                == Some("groupchat")
            || self.known_room_target(user_id).await;

        self.queue_outbound(
            user_id.to_string(),
            response.content.clone(),
            groupchat,
            xmpp_sender_device_id_from_metadata(&response.metadata),
        )
        .await
    }

    async fn health_check(&self) -> Result<(), ChannelError> {
        // Previously unconditional `Ok(())`, so a channel flapping against an
        // unreachable/unconfigured bridge still reported healthy (goal-26
        // stress finding F3). Surface sustained disconnection instead: a
        // channel that cannot hold a bound session is not delivering traffic.
        if self.connected.load(std::sync::atomic::Ordering::Acquire) {
            Ok(())
        } else {
            Err(ChannelError::HealthCheckFailed {
                name: "xmpp".into(),
                reason: "no bound XMPP session (disconnected or reconnecting)".into(),
            })
        }
    }

    async fn shutdown(&self) -> Result<(), ChannelError> {
        // Coalesced flushes are owned by the agent-level shared buffer,
        // which the agent run loop flushes before channel shutdown.
        //
        // WI#270: give the still-running client task a bounded window to
        // drain stanzas already acked to callers. Anything still pending
        // when the window ends is NOT lost — every acked message carries a
        // durable spool record (WI#277) that the next process replays on
        // bind — so the warn below is a delivery-delay notice, not data loss.
        let pending_now = self
            .outbound_pending
            .load(std::sync::atomic::Ordering::Acquire);
        if pending_now > 0 {
            let deadline = Instant::now() + OUTBOUND_SHUTDOWN_DRAIN_TIMEOUT;
            while Instant::now() < deadline
                && self
                    .outbound_pending
                    .load(std::sync::atomic::Ordering::Acquire)
                    > 0
            {
                tokio::time::sleep(OUTBOUND_DRAIN_POLL_INTERVAL).await;
            }
            let remaining = self
                .outbound_pending
                .load(std::sync::atomic::Ordering::Acquire);
            if remaining > 0 {
                tracing::warn!(
                    pending = remaining,
                    "XMPP shutdown: outbound queue did not drain; pending messages remain in the durable spool and will be sent on the next bind"
                );
            } else {
                tracing::debug!("XMPP shutdown: outbound queue drained");
            }
        }
        self.connected
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    fn conversation_context(
        &self,
        metadata: &serde_json::Value,
    ) -> std::collections::HashMap<String, String> {
        let mut ctx = std::collections::HashMap::new();
        if metadata_is_groupchat(metadata) {
            if let Some(nick) = metadata.get("xmpp_nick").and_then(|v| v.as_str()) {
                ctx.insert("sender".to_string(), nick.to_string());
            }
            if let Some(room) = metadata.get("xmpp_room").and_then(|v| v.as_str()) {
                ctx.insert("group".to_string(), room.to_string());
                ctx.insert("room".to_string(), room.to_string());
            }
        } else if let Some(from) = metadata.get("xmpp_from").and_then(|v| v.as_str()) {
            ctx.insert("sender".to_string(), from.to_string());
        }
        ctx
    }
}

/// Delivery outcome for one outbound message (WI#277). The client task maps
/// this onto the message's spool record: `Delivered` clears it, `Retry`
/// reschedules it with exponential backoff, `Undeliverable` parks it as
/// `.failed.json` for operator inspection.
#[derive(Debug)]
enum OutboundDisposition {
    Delivered,
    Retry(String),
    Undeliverable(String),
}

/// Build and send every stanza for one outbound message: the text body first
/// (if present), then one out-of-band URL per uploaded attachment (XEP-0363).
///
/// Per-part warn logging matches the pre-WI#277 behavior; what changed is the
/// aggregate return: any part that used to be silently warn-and-dropped now
/// makes the whole message `Retry` (re-sent from the spool on the next bind),
/// so multi-part messages are at-least-once at whole-message granularity —
/// a retried message can re-send parts that already went out.
#[allow(clippy::too_many_arguments)]
async fn process_outbound_message(
    client: &mut tokio_xmpp::Client,
    msg: &OutboundMessage,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
    http_upload_service: &Arc<RwLock<Option<String>>>,
) -> OutboundDisposition {
    let to_jid = match msg.to.parse::<xmpp_parsers::jid::Jid>() {
        Ok(to_jid) => to_jid,
        Err(e) => {
            tracing::warn!("XMPP outbound: invalid JID '{}': {e}", msg.to);
            // Re-parsing can never succeed: park instead of retrying.
            return OutboundDisposition::Undeliverable(format!("invalid JID '{}': {e}", msg.to));
        }
    };

    let mut transient_errors: Vec<String> = Vec::new();
    let mut any_sent = false;
    let mut any_skipped = false;

    // Upload any attachments via XEP-0363, then assemble the bodies to send:
    // the text first (if present), followed by one out-of-band URL per file.
    let mut sends: Vec<(String, bool)> = Vec::new();
    if msg.attachments.is_empty() || !msg.body.is_empty() {
        sends.push((msg.body.clone(), false));
    }
    for attachment in &msg.attachments {
        match upload_file_via_http_slot(
            client,
            config,
            http_upload_service,
            attachment,
            tx,
            reply_targets,
            omemo,
            muc_participants,
            encrypted_room_states,
            pairing_store,
            outbound_tx,
        )
        .await
        {
            Ok(get_url) => sends.push((get_url, true)),
            Err(err) => {
                tracing::warn!(
                    file = %attachment.filename,
                    error = %err,
                    "XMPP XEP-0363 upload failed; skipping attachment"
                );
                transient_errors.push(format!(
                    "attachment {} upload failed: {err}",
                    attachment.filename
                ));
            }
        }
    }

    for (body, is_file_url) in sends {
        let mut stanza = if msg.groupchat {
            if room_requires_encryption(config, bare_jid(&msg.to)) {
                match build_outbound_groupchat_stanza(
                    client,
                    to_jid.clone(),
                    body.clone(),
                    tx,
                    config,
                    reply_targets,
                    omemo,
                    muc_participants,
                    encrypted_room_states,
                    pairing_store,
                    outbound_tx,
                )
                .await
                {
                    Ok(Some(stanza)) => stanza,
                    Ok(None) => {
                        any_skipped = true;
                        continue;
                    }
                    Err(err) => {
                        omemo.record_error(err.to_string()).await;
                        tracing::warn!("XMPP encrypted room send preparation failed: {err}");
                        transient_errors
                            .push(format!("encrypted room send preparation failed: {err}"));
                        continue;
                    }
                }
            } else {
                xmpp_parsers::message::Message::groupchat(to_jid.clone())
                    .with_body(xmpp_parsers::message::Lang::from(""), body.clone())
            }
        } else {
            match build_outbound_dm_stanza(
                client,
                to_jid.clone(),
                body.clone(),
                msg.preferred_device_id,
                tx,
                config,
                reply_targets,
                omemo,
                muc_participants,
                encrypted_room_states,
                pairing_store,
                outbound_tx,
            )
            .await
            {
                Ok(Some(stanza)) => stanza,
                Ok(None) => {
                    any_skipped = true;
                    continue;
                }
                Err(err) => {
                    omemo.record_error(err.to_string()).await;
                    tracing::warn!("XMPP OMEMO send preparation failed: {err}");
                    transient_errors.push(format!("OMEMO send preparation failed: {err}"));
                    continue;
                }
            }
        };

        // For file URLs sent in cleartext, attach an XEP-0066 OOB payload so
        // clients render the file inline. Skip for OMEMO-encrypted stanzas:
        // the URL lives in the encrypted body and a cleartext OOB child would
        // leak it to the server.
        if is_file_url && !stanza_is_encrypted(&stanza) {
            stanza.payloads.push(
                Oob {
                    url: body.clone(),
                    desc: None,
                }
                .into(),
            );
        }

        match client
            .send_stanza(tokio_xmpp::Stanza::Message(stanza))
            .await
        {
            Ok(_) => any_sent = true,
            Err(e) => {
                tracing::warn!("XMPP send error: {e:?}");
                transient_errors.push(format!("send failed: {e}"));
            }
        }
    }

    if !transient_errors.is_empty() {
        return OutboundDisposition::Retry(transient_errors.join("; "));
    }
    if !any_sent && any_skipped {
        return OutboundDisposition::Undeliverable(
            "no deliverable stanza produced for message".to_string(),
        );
    }
    OutboundDisposition::Delivered
}

/// Apply the send outcome to a claimed spool record (WI#277). Bookkeeping
/// failures leave the record on disk (claimed or pending), so the message is
/// retried on the next bind rather than lost — log and move on.
fn resolve_spool_outcome(
    spool: &OutboundSpool,
    claimed: &SpooledMessage,
    disposition: OutboundDisposition,
) {
    let result = match &disposition {
        OutboundDisposition::Delivered => spool.complete(&claimed.key),
        OutboundDisposition::Retry(error) => spool.fail_transient(claimed, error),
        OutboundDisposition::Undeliverable(error) => spool.fail_permanent(claimed, error),
    };
    if let Err(err) = result {
        tracing::warn!(key = %claimed.key, error = %err, "XMPP spool bookkeeping failed");
    }
}

/// WI#277: after every (re)bind, replay persisted outbound messages that the
/// previous process (or the pre-reconnect queue) acked but never sent. Runs
/// after room joins and the OMEMO publish so encrypted sends see fresh state.
/// Replayed sends bypass the hourly rate limiter: they were already accepted
/// and counted when the original caller was acked.
#[allow(clippy::too_many_arguments)]
async fn drain_outbound_spool(
    client: &mut tokio_xmpp::Client,
    spool: &OutboundSpool,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
    http_upload_service: &Arc<RwLock<Option<String>>>,
    outbound_pending: &Arc<std::sync::atomic::AtomicUsize>,
) {
    let keys = match spool.list_pending() {
        Ok(keys) => keys,
        Err(err) => {
            tracing::warn!(error = %err, "XMPP outbound spool scan failed");
            return;
        }
    };
    if keys.is_empty() {
        return;
    }
    tracing::info!(
        count = keys.len(),
        "XMPP outbound spool: replaying persisted messages"
    );
    for key in keys {
        let claimed = match spool.claim(&key) {
            Ok(Some(claimed)) => claimed,
            Ok(None) => continue,
            Err(err) => {
                tracing::warn!(key, error = %err, "XMPP spool claim during replay failed");
                continue;
            }
        };
        // Count replayed sends as pending so the graceful-shutdown drain
        // (WI#270) waits for them too.
        outbound_pending.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let pending_slot = OutboundPendingSlot(Arc::clone(outbound_pending));
        let msg = claimed.message();
        let disposition = process_outbound_message(
            client,
            &msg,
            tx,
            config,
            reply_targets,
            omemo,
            muc_participants,
            encrypted_room_states,
            pairing_store,
            outbound_tx,
            http_upload_service,
        )
        .await;
        drop(pending_slot);
        resolve_spool_outcome(spool, &claimed, disposition);
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_stanza(
    client: &mut tokio_xmpp::Client,
    stanza: tokio_xmpp::Stanza,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<(), ChannelError> {
    match stanza {
        tokio_xmpp::Stanza::Message(msg) => {
            handle_message_stanza(
                msg,
                tx,
                config,
                reply_targets,
                omemo,
                muc_participants,
                encrypted_room_states,
                pairing_store,
                outbound_tx,
            )
            .await?;
        }
        tokio_xmpp::Stanza::Presence(presence) => {
            handle_presence_stanza(presence, config, muc_participants, encrypted_room_states).await;
        }
        tokio_xmpp::Stanza::Iq(iq) => {
            if let Some(reply) = build_iq_reply(&iq)
                && let Err(e) = client.send_stanza(tokio_xmpp::Stanza::Iq(reply)).await
            {
                tracing::warn!("XMPP IQ reply send failed: {e}");
            }
        }
    }
    Ok(())
}

fn delayed_message_age_secs(
    msg: &xmpp_parsers::message::Message,
    now: DateTime<Utc>,
) -> Option<u64> {
    msg.payloads
        .iter()
        .filter_map(|payload| Delay::try_from(payload.clone()).ok())
        .map(|delay| {
            let stamp = delay.stamp.0.with_timezone(&Utc);
            u64::try_from(now.signed_duration_since(stamp).num_seconds()).unwrap_or(0)
        })
        .max()
}

#[allow(clippy::too_many_arguments)]
async fn handle_message_stanza(
    msg: xmpp_parsers::message::Message,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<(), ChannelError> {
    let msg_type = &msg.type_;
    match msg_type {
        MessageType::Chat | MessageType::Groupchat => {}
        _ => return Ok(()),
    }

    let from_jid = match &msg.from {
        Some(jid) => jid.to_string(),
        None => return Ok(()),
    };
    if let Some(age_secs) = delayed_message_age_secs(&msg, Utc::now()).filter(|age| {
        config.max_delayed_message_age_secs > 0 && *age > config.max_delayed_message_age_secs
    }) {
        tracing::warn!(
            from = %from_jid,
            age_secs,
            max_delayed_message_age_secs = config.max_delayed_message_age_secs,
            "Dropping old XMPP delayed-delivery message instead of emitting it as new"
        );
        return Ok(());
    }
    let sender_bare = bare_jid(&from_jid).to_string();

    match msg_type {
        MessageType::Chat => match config.dm_policy.as_str() {
            "open" => {}
            "pairing" => {
                if !is_sender_allowed_with_pairing(config, &sender_bare, pairing_store) {
                    handle_pairing_request(pairing_store, outbound_tx, &sender_bare).await?;
                    return Ok(());
                }
            }
            "allowlist" => {
                if !is_jid_allowed(&sender_bare, &config.allow_from) {
                    tracing::debug!(
                        from = %sender_bare,
                        "XMPP DM from non-allowlisted sender, dropping"
                    );
                    return Ok(());
                }
            }
            other => {
                tracing::warn!(
                    policy = %other,
                    "XMPP DM policy not recognized, falling back to allowlist"
                );
                if !is_jid_allowed(&sender_bare, &config.allow_from) {
                    tracing::debug!(
                        from = %sender_bare,
                        "XMPP DM from non-allowlisted sender, dropping"
                    );
                    return Ok(());
                }
            }
        },
        MessageType::Groupchat => {
            let room = bare_jid(&from_jid);
            if !is_jid_allowed(room, &config.allow_rooms) {
                tracing::debug!(room = %room, "XMPP groupchat from non-allowlisted room, dropping");
                return Ok(());
            }
        }
        _ => return Ok(()),
    }

    let room_jid =
        matches!(msg_type, MessageType::Groupchat).then(|| bare_jid(&from_jid).to_string());
    let encrypted_room = room_jid
        .as_deref()
        .is_some_and(|room| room_requires_encryption(config, room));

    let mut sender_device_id = None;
    // Refuse a foreign-namespace container before anything else touches it. It
    // must not reach the legacy session cipher, and it must not be mistaken
    // for a plaintext message by either fallback below. This runs for every
    // message type: an unencrypted groupchat would otherwise take the
    // plaintext branch and deliver the body of an encrypted stanza as cleartext.
    if let Some(foreign) = find_foreign_omemo_payload(&msg.payloads) {
        let namespace = foreign.ns().to_string();
        omemo
            .record_error(format!(
                "refused an encrypted payload in unsupported namespace {} from {}",
                namespace, from_jid
            ))
            .await;
        tracing::warn!(
            from = %from_jid,
            namespace = %namespace,
            "Refusing encrypted payload in an unsupported OMEMO namespace"
        );
        return Ok(());
    }
    let content = if !matches!(msg_type, MessageType::Groupchat) || encrypted_room {
        if let Some(encrypted_elem) = find_omemo_payload(&msg.payloads) {
            match Encrypted::try_from(encrypted_elem.clone()) {
                Ok(encrypted) => {
                    sender_device_id = Some(encrypted.header.sid);
                    let sender_device_id = encrypted.header.sid;
                    let decrypt_sender = if encrypted_room {
                        let Some(room) = room_jid.as_deref() else {
                            return Ok(());
                        };
                        let Some(nick) = jid_resource(&from_jid) else {
                            omemo
                                .record_error(format!(
                                    "encrypted room message from {} is missing an occupant nick",
                                    from_jid
                                ))
                                .await;
                            return Ok(());
                        };
                        let states = encrypted_room_states.read().await;
                        let Some(state) = states.get(room) else {
                            omemo
                                .record_error(format!(
                                    "encrypted room {} has no cached room state",
                                    room
                                ))
                                .await;
                            return Ok(());
                        };
                        if state.self_nick.as_deref() == Some(nick) {
                            return Ok(());
                        }
                        let Some(real_jid) = state.occupant_real_jids.get(nick).cloned() else {
                            omemo
                                .record_error(format!(
                                    "encrypted room {} has no real JID mapping for occupant {}",
                                    room, nick
                                ))
                                .await;
                            return Ok(());
                        };
                        real_jid
                    } else {
                        sender_bare.clone()
                    };
                    match omemo
                        .decrypt(&decrypt_sender, sender_device_id, encrypted)
                        .await
                    {
                        Ok(result) => result.plaintext,
                        Err(e) => {
                            omemo
                                .record_error(format!(
                                    "OMEMO decrypt failed from {}: {}",
                                    sender_bare, e
                                ))
                                .await;
                            tracing::warn!("OMEMO decrypt failed from {}: {}", sender_bare, e);
                            if encrypted_room {
                                return Ok(());
                            }
                            let Some(body) = receive_plaintext_fallback_body(
                                config,
                                &msg,
                                &sender_bare,
                                "decrypt_failure",
                                omemo.kex_policy(),
                            ) else {
                                return Ok(());
                            };
                            body
                        }
                    }
                }
                Err(err) => {
                    omemo
                        .record_error(format!(
                            "OMEMO payload parse failed from {}: {:?}",
                            from_jid, err
                        ))
                        .await;
                    tracing::warn!("OMEMO payload parse failed from {}: {:?}", from_jid, err);
                    if encrypted_room {
                        return Ok(());
                    }
                    let Some(body) = receive_plaintext_fallback_body(
                        config,
                        &msg,
                        &from_jid,
                        "parse_failure",
                        omemo.kex_policy(),
                    ) else {
                        return Ok(());
                    };
                    body
                }
            }
        } else {
            if encrypted_room {
                omemo
                    .record_error(format!(
                        "encrypted room message from {} arrived without an OMEMO payload",
                        from_jid
                    ))
                    .await;
                return Ok(());
            }
            extract_body_from_message(&msg).unwrap_or_default()
        }
    } else {
        extract_body_from_message(&msg).unwrap_or_default()
    };

    let has_oob = msg
        .payloads
        .iter()
        .any(|p| Oob::try_from(p.clone()).is_ok());
    if content.trim().is_empty() && !has_oob {
        return Ok(());
    }

    let is_groupchat = matches!(msg_type, MessageType::Groupchat);
    if is_groupchat && let (Some(room), Some(nick)) = (room_jid.as_deref(), jid_resource(&from_jid))
    {
        let states = encrypted_room_states.read().await;
        if states
            .get(room)
            .and_then(|state| state.self_nick.as_deref())
            == Some(nick)
        {
            tracing::debug!(room = %room, nick = %nick, "Dropping self-authored XMPP groupchat");
            return Ok(());
        }
    }
    let target_jid = room_jid.clone().unwrap_or_else(|| sender_bare.clone());
    let thread_id = thread_id_from_jid(&target_jid);
    let sender_id = if is_groupchat {
        from_jid.clone()
    } else {
        sender_bare.clone()
    };

    let mut metadata = serde_json::json!({
        "chat_type": if is_groupchat { "group" } else { "private" },
        "xmpp_from": sender_bare,
        "xmpp_target": target_jid.clone(),
        "xmpp_type": if is_groupchat { "groupchat" } else { "chat" },
    });
    if let Some(device_id) = sender_device_id {
        metadata["xmpp_sender_device_id"] = serde_json::json!(device_id);
    }
    if let Some(room) = &room_jid {
        metadata["xmpp_room"] = serde_json::Value::String(room.clone());
        if let Some(nick) = jid_resource(&from_jid) {
            metadata["xmpp_nick"] = serde_json::Value::String(nick.to_string());
        }
        muc_participants
            .write()
            .await
            .entry(room.clone())
            .or_insert_with(HashSet::new);
    }

    let mut incoming = IncomingMessage::new("xmpp", target_jid.clone(), content)
        .with_owner_id(&config.jid)
        .with_thread(&thread_id)
        .with_sender_id(sender_id)
        .with_metadata(metadata);
    if is_groupchat && let Some(nick) = jid_resource(&from_jid) {
        incoming = incoming.with_user_name(nick);
    }

    let job = InboundAttachmentJob {
        payloads: msg.payloads,
        incoming,
        target_jid,
    };
    if let Ok(inbound_attachment_tx) = INBOUND_ATTACHMENT_TX.try_with(Clone::clone) {
        queue_or_deliver_inbound_job(&inbound_attachment_tx, job, tx, reply_targets).await;
    } else {
        deliver_inbound_attachment_job(job, tx, reply_targets).await;
    }

    Ok(())
}

async fn handle_presence_stanza(
    presence: xmpp_parsers::presence::Presence,
    config: &XmppConfig,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
) {
    let from_jid = match &presence.from {
        Some(jid) => jid.to_string(),
        None => return,
    };

    let is_muc = presence.payloads.iter().any(|p| {
        p.ns() == "http://jabber.org/protocol/muc#user"
            || p.ns() == "http://jabber.org/protocol/muc"
    });

    if !is_muc {
        return;
    }

    let room_jid = bare_jid(&from_jid).to_string();
    let participant = jid_resource(&from_jid)
        .unwrap_or(room_jid.as_str())
        .to_string();

    let mut participants = muc_participants.write().await;
    match presence.type_ {
        PresenceType::None => {
            participants
                .entry(room_jid.clone())
                .or_insert_with(HashSet::new)
                .insert(participant);
        }
        PresenceType::Unavailable => {
            if let Some(set) = participants.get_mut(&room_jid) {
                set.remove(&participant);
            }
        }
        _ => {}
    }

    let Some(muc_user) = presence
        .payloads
        .iter()
        .find(|payload| payload.name() == "x" && payload.ns() == ns::MUC_USER)
        .cloned()
        .and_then(|payload| MucUser::try_from(payload).ok())
    else {
        return;
    };

    let mut states = encrypted_room_states.write().await;
    let state = states
        .entry(room_jid.clone())
        .or_insert_with(EncryptedRoomState::default);
    let is_self_presence = muc_user.status.contains(&MucStatus::SelfPresence);
    if is_self_presence
        && let Some(nick) = muc_user
            .items
            .iter()
            .find_map(|item| item.nick.as_deref())
            .or_else(|| jid_resource(&from_jid))
            .filter(|nick| !nick.is_empty())
            .map(ToOwned::to_owned)
    {
        state.self_nick = Some(nick);
    }

    if !room_requires_encryption(config, &room_jid) {
        return;
    }

    for item in muc_user.items {
        let nick = item
            .nick
            .as_deref()
            .or_else(|| jid_resource(&from_jid))
            .filter(|nick| !nick.is_empty())
            .map(ToOwned::to_owned);
        let real_jid = item
            .jid
            .as_ref()
            .map(ToString::to_string)
            .map(|jid| bare_jid(&jid).to_string());

        if let (Some(nick), Some(real_jid)) = (nick.as_deref(), real_jid.as_deref()) {
            if presence.type_ == PresenceType::Unavailable {
                state.occupant_real_jids.remove(nick);
            } else {
                state
                    .occupant_real_jids
                    .insert(nick.to_string(), real_jid.to_string());
            }
        }
        if let Some(real_jid) = real_jid {
            match item.affiliation {
                MucAffiliation::Member | MucAffiliation::Admin | MucAffiliation::Owner => {
                    state.members.insert(real_jid);
                }
                MucAffiliation::None | MucAffiliation::Outcast => {
                    state.members.remove(&real_jid);
                }
            }
        }
    }

    if muc_user.status.contains(&MucStatus::ConfigRoomNonAnonymous) {
        state.non_anonymous = true;
    }
}

#[allow(clippy::too_many_arguments)]
async fn build_outbound_dm_stanza(
    client: &mut tokio_xmpp::Client,
    to_jid: xmpp_parsers::jid::Jid,
    body: String,
    preferred_device_id: Option<u32>,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<Option<xmpp_parsers::message::Message>, ChannelError> {
    if !omemo.diagnostics().await.bundle_published
        && let Err(err) = publish_omemo_state(
            client,
            tx,
            config,
            reply_targets,
            omemo,
            muc_participants,
            encrypted_room_states,
            pairing_store,
            outbound_tx,
        )
        .await
    {
        let target_bare = bare_jid(&to_jid.to_string()).to_string();
        let policy = omemo.kex_policy();
        if let Some(stanza) = maybe_fallback_plaintext_dm(
            config,
            &to_jid,
            &body,
            &target_bare,
            "local_publish",
            &err,
            policy,
        ) {
            return Ok(Some(stanza));
        }
        return Err(err);
    }

    let target_bare = bare_jid(&to_jid.to_string()).to_string();
    let mut recipients = match fetch_recipient_bundles(
        client,
        &target_bare,
        None,
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await
    {
        Ok(recipients) => recipients,
        Err(err) => {
            if let Some(stanza) = maybe_fallback_plaintext_dm(
                config,
                &to_jid,
                &body,
                &target_bare,
                "recipient_devices",
                &err,
                omemo.kex_policy(),
            ) {
                return Ok(Some(stanza));
            }
            return Err(err);
        }
    };
    if let Some(device_id) = preferred_device_id {
        let already_targeted = recipients
            .iter()
            .any(|recipient| recipient.jid == target_bare && recipient.device_id == device_id);
        if !already_targeted
            && omemo
                .has_session(&target_bare, device_id)
                .await
                .map_err(|e| ChannelError::SendFailed {
                    name: "xmpp".into(),
                    reason: format!("OMEMO session lookup failed: {e}"),
                })?
        {
            recipients.push(session_only_remote_bundle(&target_bare, device_id));
        }
    }

    let own_bare = bare_jid(&config.jid).to_string();
    let own_device_id = omemo.device_id().await;
    if own_bare != target_bare {
        let own_devices = match fetch_recipient_bundles(
            client,
            &own_bare,
            Some(own_device_id),
            tx,
            config,
            reply_targets,
            omemo,
            muc_participants,
            encrypted_room_states,
            pairing_store,
            outbound_tx,
        )
        .await
        {
            Ok(devices) => devices,
            Err(err) => {
                if let Some(stanza) = maybe_fallback_plaintext_dm(
                    config,
                    &to_jid,
                    &body,
                    &target_bare,
                    "own_devices",
                    &err,
                    omemo.kex_policy(),
                ) {
                    return Ok(Some(stanza));
                }
                return Err(err);
            }
        };
        recipients.extend(own_devices);
    }

    if recipients.is_empty() {
        return no_recipients_plaintext_dm(config, to_jid, body, &target_bare, omemo.kex_policy());
    }

    let encrypted =
        omemo
            .encrypt(&body, recipients)
            .await
            .map_err(|e| ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: format!("OMEMO encrypt failed: {e}"),
            })?;

    let mut message = xmpp_parsers::message::Message::chat(to_jid);
    message.payloads.push(encrypted.into());
    message.payloads.push(
        ExplicitMessageEncryption {
            namespace: ns::LEGACY_OMEMO.to_string(),
            name: Some("OMEMO".to_string()),
        }
        .into(),
    );
    message.payloads.push(store_hint_element());

    Ok(Some(message))
}

#[allow(clippy::too_many_arguments)]
async fn encrypted_room_recipients(
    client: &mut tokio_xmpp::Client,
    room_jid: &str,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<Vec<RemoteDeviceBundle>, ChannelError> {
    let should_refresh = {
        let states = encrypted_room_states.read().await;
        match states.get(room_jid) {
            Some(state) => !state.ready || state.members.is_empty(),
            None => true,
        }
    };
    if should_refresh {
        refresh_encrypted_room_state(
            client,
            room_jid,
            tx,
            config,
            reply_targets,
            omemo,
            muc_participants,
            encrypted_room_states,
            pairing_store,
            outbound_tx,
        )
        .await?;
    }

    let room_state = {
        let states = encrypted_room_states.read().await;
        states
            .get(room_jid)
            .cloned()
            .ok_or_else(|| ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: format!("encrypted room {} has no runtime state", room_jid),
            })?
    };
    if !room_state.ready {
        return Err(ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: room_state
                .last_error
                .unwrap_or_else(|| format!("encrypted room {} is not ready", room_jid)),
        });
    }

    let own_bare = bare_jid(&config.jid).to_string();
    let own_device_id = omemo.device_id().await;
    let mut recipients = Vec::new();
    for member in room_state.members {
        let exclude_device_id = (member == own_bare).then_some(own_device_id);
        recipients.extend(
            fetch_recipient_bundles(
                client,
                &member,
                exclude_device_id,
                tx,
                config,
                reply_targets,
                omemo,
                muc_participants,
                encrypted_room_states,
                pairing_store,
                outbound_tx,
            )
            .await?,
        );
    }
    Ok(recipients)
}

#[allow(clippy::too_many_arguments)]
async fn build_outbound_groupchat_stanza(
    client: &mut tokio_xmpp::Client,
    to_jid: xmpp_parsers::jid::Jid,
    body: String,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<Option<xmpp_parsers::message::Message>, ChannelError> {
    if !omemo.diagnostics().await.bundle_published {
        publish_omemo_state(
            client,
            tx,
            config,
            reply_targets,
            omemo,
            muc_participants,
            encrypted_room_states,
            pairing_store,
            outbound_tx,
        )
        .await?;
    }

    let room_jid = bare_jid(&to_jid.to_string()).to_string();
    let recipients = encrypted_room_recipients(
        client,
        &room_jid,
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;
    if recipients.is_empty() {
        let reason = format!("encrypted room {} has no OMEMO recipient devices", room_jid);
        record_encrypted_room_error(encrypted_room_states, &room_jid, reason.clone()).await;
        return Err(ChannelError::SendFailed {
            name: "xmpp".into(),
            reason,
        });
    }

    let encrypted =
        omemo
            .encrypt(&body, recipients)
            .await
            .map_err(|e| ChannelError::SendFailed {
                name: "xmpp".into(),
                reason: format!("OMEMO encrypt failed: {e}"),
            })?;

    let mut message = xmpp_parsers::message::Message::groupchat(to_jid);
    message.payloads.push(encrypted.into());
    message.payloads.push(
        ExplicitMessageEncryption {
            namespace: ns::LEGACY_OMEMO.to_string(),
            name: Some("OMEMO".to_string()),
        }
        .into(),
    );
    message.payloads.push(store_hint_element());
    Ok(Some(message))
}

#[allow(clippy::too_many_arguments)]
async fn publish_omemo_state(
    client: &mut tokio_xmpp::Client,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<(), ChannelError> {
    let local_device_id = omemo.device_id().await;
    let bare_self = bare_jid(&config.jid).to_string();
    let mut devices = fetch_omemo_device_list(
        client,
        &bare_self,
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await
    .unwrap_or_default();
    if !devices.contains(&local_device_id) {
        devices.push(local_device_id);
    }
    devices.sort_unstable();
    devices.dedup();

    publish_pep_payload(
        client,
        ns::LEGACY_OMEMO_DEVICELIST,
        DeviceList {
            devices: devices.into_iter().map(|id| Device { id }).collect(),
        },
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;

    let bundle = omemo.bundle().await.map_err(|e| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("OMEMO bundle build failed: {e}"),
    })?;

    publish_pep_payload(
        client,
        &format!("{}:{}", ns::LEGACY_OMEMO_BUNDLES, local_device_id),
        bundle,
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;

    omemo.mark_bundle_published().await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn fetch_recipient_bundles(
    client: &mut tokio_xmpp::Client,
    bare_jid_str: &str,
    exclude_device_id: Option<u32>,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<Vec<RemoteDeviceBundle>, ChannelError> {
    let device_ids = fetch_omemo_device_list(
        client,
        bare_jid_str,
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;

    let mut bundles = Vec::new();
    for device_id in device_ids {
        if Some(device_id) == exclude_device_id {
            continue;
        }
        if let Some(bundle) = fetch_omemo_bundle(
            client,
            bare_jid_str,
            device_id,
            tx,
            config,
            reply_targets,
            omemo,
            muc_participants,
            encrypted_room_states,
            pairing_store,
            outbound_tx,
        )
        .await?
        {
            bundles.push(RemoteDeviceBundle {
                jid: bare_jid_str.to_string(),
                device_id,
                bundle,
            });
        }
    }

    Ok(bundles)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_omemo_device_list(
    client: &mut tokio_xmpp::Client,
    bare_jid_str: &str,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<Vec<u32>, ChannelError> {
    let to = bare_jid_str
        .parse::<xmpp_parsers::jid::Jid>()
        .map_err(|e| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("invalid JID '{}': {e}", bare_jid_str),
        })?;
    let payload = send_iq_request(
        client,
        Some(to),
        tokio_xmpp::IqRequest::Get(
            PubSub::Items(latest_pubsub_items_request(ns::LEGACY_OMEMO_DEVICELIST)).into(),
        ),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;

    let Some(payload) = payload else {
        return Ok(Vec::new());
    };
    let pubsub = PubSub::try_from(payload).map_err(|e| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("failed to parse OMEMO device list response: {e}"),
    })?;
    let PubSub::Items(items) = pubsub else {
        return Ok(Vec::new());
    };
    let Some(payload) = latest_pubsub_payload(items) else {
        return Ok(Vec::new());
    };
    let device_list = DeviceList::try_from(payload).map_err(|e| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("failed to parse OMEMO device list payload: {e}"),
    })?;
    let devices: Vec<u32> = device_list
        .devices
        .into_iter()
        .map(|device| device.id)
        .collect();
    let _ = omemo.save_remote_device_list(bare_jid_str, &devices).await;
    Ok(devices)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_omemo_bundle(
    client: &mut tokio_xmpp::Client,
    bare_jid_str: &str,
    device_id: u32,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<Option<Bundle>, ChannelError> {
    let to = bare_jid_str
        .parse::<xmpp_parsers::jid::Jid>()
        .map_err(|e| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("invalid JID '{}': {e}", bare_jid_str),
        })?;
    let node = format!("{}:{}", ns::LEGACY_OMEMO_BUNDLES, device_id);
    let payload = send_iq_request(
        client,
        Some(to),
        tokio_xmpp::IqRequest::Get(PubSub::Items(latest_pubsub_items_request(&node)).into()),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;

    let Some(payload) = payload else {
        return Ok(None);
    };
    let pubsub = PubSub::try_from(payload).map_err(|e| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("failed to parse OMEMO bundle response: {e}"),
    })?;
    let PubSub::Items(items) = pubsub else {
        return Ok(None);
    };
    let Some(payload) = latest_pubsub_payload(items) else {
        return Ok(None);
    };
    let bundle = Bundle::try_from(payload.clone()).map_err(|e| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("failed to parse OMEMO bundle payload: {e}"),
    })?;
    let _ = omemo
        .save_remote_bundle(bare_jid_str, device_id, &bundle)
        .await;
    Ok(Some(bundle))
}

#[allow(clippy::too_many_arguments)]
async fn publish_pep_payload<P>(
    client: &mut tokio_xmpp::Client,
    node: &str,
    payload: P,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<(), ChannelError>
where
    P: PubSubPayload + Clone,
{
    let publish = Publish {
        node: NodeName(node.to_string()),
        items: vec![PubSubItem::new(None, None, Some(payload))],
    };
    let publish_with_options = send_iq_request(
        client,
        None,
        tokio_xmpp::IqRequest::Set(
            PubSub::Publish {
                publish: publish.clone(),
                publish_options: Some(omemo_publish_options()),
            }
            .into(),
        ),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await;

    match publish_with_options {
        Ok(_) => Ok(()),
        Err(err) if is_xmpp_iq_error(&err) => {
            tracing::warn!(
                node,
                error = %err,
                "XMPP PEP publish with publish-options was rejected, retrying without publish-options"
            );
            send_iq_request(
                client,
                None,
                tokio_xmpp::IqRequest::Set(
                    PubSub::Publish {
                        publish,
                        publish_options: None,
                    }
                    .into(),
                ),
                tx,
                config,
                reply_targets,
                omemo,
                muc_participants,
                encrypted_room_states,
                pairing_store,
                outbound_tx,
            )
            .await?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn build_iq_request(
    id: String,
    to: Option<xmpp_parsers::jid::Jid>,
    request: tokio_xmpp::IqRequest,
) -> Iq {
    match request {
        tokio_xmpp::IqRequest::Get(payload) => Iq::Get {
            from: None,
            to,
            id,
            payload,
        },
        tokio_xmpp::IqRequest::Set(payload) => Iq::Set {
            from: None,
            to,
            id,
            payload,
        },
    }
}

/// Build the IQ reply for an incoming request stanza, or `None` if the stanza
/// is itself a response (result/error) we must not reply to.
///
/// Answers `disco#info` (XEP-0030) with our advertised identity/features and
/// `ping` (XEP-0199) with an empty result. Every other get/set receives
/// `service-unavailable` — RFC 6120 §8.2.3 requires an unhandled IQ to get a
/// reply rather than be silently dropped.
fn build_iq_reply(iq: &Iq) -> Option<Iq> {
    match iq {
        Iq::Get {
            from, id, payload, ..
        } => Some(if payload.is("query", ns::DISCO_INFO) {
            disco_info_reply(from.clone(), id.clone(), requested_disco_node(payload))
        } else if payload.is("ping", ns::PING) {
            Iq::Result {
                from: None,
                to: from.clone(),
                id: id.clone(),
                payload: None,
            }
        } else {
            iq_service_unavailable(from.clone(), id.clone())
        }),
        Iq::Set { from, id, .. } => Some(iq_service_unavailable(from.clone(), id.clone())),
        Iq::Result { .. } | Iq::Error { .. } => None,
    }
}

/// The `node` attribute a `disco#info` get asked about, if any.
fn requested_disco_node(payload: &Element) -> Option<&str> {
    payload.attr("node")
}

/// Answer a `disco#info` get (XEP-0030 §3.2).
///
/// A node-less query gets the node-less result. A query for the node we
/// currently advertise in presence gets that exact node mirrored back with the
/// identity and feature set the advertised `ver` was computed from. A query for
/// any other node names a different item, so it is refused with
/// `item-not-found` rather than answered with a result for the wrong node.
fn disco_info_reply(
    to: Option<xmpp_parsers::jid::Jid>,
    id: String,
    requested_node: Option<&str>,
) -> Iq {
    if !requested_node_is_advertised(requested_node) {
        return iq_item_not_found(to, id);
    }
    let mut result = lunarwing_disco_info();
    result.node = requested_node.map(str::to_string);
    Iq::Result {
        from: None,
        to,
        id,
        payload: Some(result.into()),
    }
}

/// Construct an `<iq type='error'>` carrying `item-not-found`.
fn iq_item_not_found(to: Option<xmpp_parsers::jid::Jid>, id: String) -> Iq {
    Iq::Error {
        from: None,
        to,
        id,
        error: StanzaError::new(ErrorType::Cancel, DefinedCondition::ItemNotFound, "", ""),
        payload: None,
    }
}

/// Construct an `<iq type='error'>` carrying `service-unavailable`.
fn iq_service_unavailable(to: Option<xmpp_parsers::jid::Jid>, id: String) -> Iq {
    Iq::Error {
        from: None,
        to,
        id,
        error: StanzaError::new(
            ErrorType::Cancel,
            DefinedCondition::ServiceUnavailable,
            "",
            "",
        ),
        payload: None,
    }
}

fn matching_iq_response(
    iq: Iq,
    expected_id: &str,
) -> Option<Result<Option<Element>, ChannelError>> {
    match iq {
        Iq::Result { id, payload, .. } if id == expected_id => Some(Ok(payload)),
        Iq::Error { id, error, .. } if id == expected_id => Some(Err(ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("XMPP IQ returned error: {:?}", error),
        })),
        _ => None,
    }
}

fn omemo_publish_options() -> PublishOptions {
    PublishOptions {
        form: Some(DataForm::new(
            DataFormType::Submit,
            "http://jabber.org/protocol/pubsub#publish-options",
            vec![Field::new("pubsub#access_model", FieldType::ListSingle).with_value("open")],
        )),
    }
}

fn is_xmpp_iq_error(err: &ChannelError) -> bool {
    matches!(
        err,
        ChannelError::SendFailed { name, reason }
            if name == "xmpp" && reason.starts_with("XMPP IQ returned error:")
    )
}

fn latest_pubsub_items_request(node: &str) -> Items {
    let mut items = Items::new(node);
    items.max_items = Some(1);
    items
}

fn latest_pubsub_payload(items: Items) -> Option<Element> {
    items.items.into_iter().rev().find_map(|item| item.payload)
}

/// Maximum time to wait for a single XEP-0363 HTTP PUT upload to complete.
/// Bounds how long the client task can block on a slow upload.
const HTTP_UPLOAD_PUT_TIMEOUT_SECS: u64 = 120;

/// Returns true if the message carries an OMEMO `<encrypted>` payload, i.e. the
/// body is end-to-end encrypted and a cleartext OOB child must not be added.
fn stanza_is_encrypted(message: &xmpp_parsers::message::Message) -> bool {
    message
        .payloads
        .iter()
        .any(|payload| payload.name() == "encrypted")
}

/// Query disco#info on an entity and return its parsed result.
#[allow(clippy::too_many_arguments)]
async fn disco_info_result(
    client: &mut tokio_xmpp::Client,
    jid: xmpp_parsers::jid::Jid,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<DiscoInfoResult, ChannelError> {
    let payload = send_iq_request(
        client,
        Some(jid),
        tokio_xmpp::IqRequest::Get(DiscoInfoQuery { node: None }.into()),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?
    .ok_or_else(|| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: "empty disco#info response".into(),
    })?;
    DiscoInfoResult::try_from(payload).map_err(|e| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("failed to parse disco#info payload: {e}"),
    })
}

/// Resolve (and cache) the XEP-0363 HTTP upload service JID for the connected
/// server. Checks the server domain first, then disco#items components.
#[allow(clippy::too_many_arguments)]
async fn discover_http_upload_service(
    client: &mut tokio_xmpp::Client,
    config: &XmppConfig,
    cache: &Arc<RwLock<Option<String>>>,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<String, ChannelError> {
    if let Some(service) = cache.read().await.clone() {
        return Ok(service);
    }

    let domain = bare_jid(&config.jid)
        .split('@')
        .nth(1)
        .filter(|domain| !domain.is_empty())
        .ok_or_else(|| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("cannot derive server domain from JID '{}'", config.jid),
        })?
        .to_string();
    let domain_jid: xmpp_parsers::jid::Jid =
        domain.parse().map_err(|e| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("invalid server domain JID '{domain}': {e}"),
        })?;

    let has_upload_feature =
        |info: &DiscoInfoResult| info.features.iter().any(|f| *f == ns::HTTP_UPLOAD);

    // 1. The server domain itself may host the upload service.
    if let Ok(info) = disco_info_result(
        client,
        domain_jid.clone(),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await
        && has_upload_feature(&info)
    {
        cache.write().await.replace(domain.clone());
        return Ok(domain);
    }

    // 2. Otherwise enumerate components and probe each one.
    let items_payload = send_iq_request(
        client,
        Some(domain_jid),
        tokio_xmpp::IqRequest::Get(
            DiscoItemsQuery {
                node: None,
                rsm: None,
            }
            .into(),
        ),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?
    .ok_or_else(|| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: "empty disco#items response".into(),
    })?;
    let items =
        DiscoItemsResult::try_from(items_payload).map_err(|e| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("failed to parse disco#items payload: {e}"),
        })?;

    for item in items.items {
        let item_jid = item.jid.clone();
        if let Ok(info) = disco_info_result(
            client,
            item_jid.clone(),
            tx,
            config,
            reply_targets,
            omemo,
            muc_participants,
            encrypted_room_states,
            pairing_store,
            outbound_tx,
        )
        .await
            && has_upload_feature(&info)
        {
            let service = item_jid.to_string();
            cache.write().await.replace(service.clone());
            return Ok(service);
        }
    }

    Err(ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: "server does not advertise an XEP-0363 HTTP upload service".into(),
    })
}

/// Request an upload slot (PUT/GET URLs) from the upload service.
#[allow(clippy::too_many_arguments)]
async fn request_upload_slot(
    client: &mut tokio_xmpp::Client,
    service_jid: xmpp_parsers::jid::Jid,
    filename: String,
    size: u64,
    content_type: String,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<SlotResult, ChannelError> {
    let request = SlotRequest {
        filename,
        size,
        content_type: Some(content_type),
    };
    let payload = send_iq_request(
        client,
        Some(service_jid),
        tokio_xmpp::IqRequest::Get(request.into()),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?
    .ok_or_else(|| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: "empty HTTP upload slot response".into(),
    })?;
    SlotResult::try_from(payload).map_err(|e| ChannelError::SendFailed {
        name: "xmpp".into(),
        reason: format!("failed to parse HTTP upload slot: {e}"),
    })
}

/// PUT the file bytes to the slot's upload URL, applying any required headers.
async fn http_put_file(
    slot: &SlotResult,
    content_type: &str,
    data: &[u8],
) -> Result<(), ChannelError> {
    let http = crate::net::tls_kex::observed_client_builder()
        .timeout(std::time::Duration::from_secs(HTTP_UPLOAD_PUT_TIMEOUT_SECS))
        .build()
        .map_err(|e| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("failed to build HTTP upload client: {e}"),
        })?;

    let mut request = http
        .put(&slot.put.url)
        .header(reqwest::header::CONTENT_TYPE, content_type)
        .body(data.to_vec());
    for header in &slot.put.headers {
        request = request.header(header.name.as_str(), header.value.clone());
    }

    let response = crate::net::tls_kex::send_observed(request)
        .await
        .map_err(|e| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("HTTP upload PUT failed: {e}"),
        })?;
    if !response.status().is_success() {
        return Err(ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("HTTP upload PUT returned status {}", response.status()),
        });
    }
    Ok(())
}

/// Upload one attachment via XEP-0363 and return the public GET URL.
#[allow(clippy::too_many_arguments)]
async fn upload_file_via_http_slot(
    client: &mut tokio_xmpp::Client,
    config: &XmppConfig,
    cache: &Arc<RwLock<Option<String>>>,
    attachment: &OutboundAttachment,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<String, ChannelError> {
    let service = discover_http_upload_service(
        client,
        config,
        cache,
        tx,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;
    let service_jid: xmpp_parsers::jid::Jid =
        service.parse().map_err(|e| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("invalid HTTP upload service JID '{service}': {e}"),
        })?;

    let slot = request_upload_slot(
        client,
        service_jid,
        attachment.filename.clone(),
        attachment.data.len() as u64,
        attachment.mime_type.clone(),
        tx,
        config,
        reply_targets,
        omemo,
        muc_participants,
        encrypted_room_states,
        pairing_store,
        outbound_tx,
    )
    .await?;

    http_put_file(&slot, &attachment.mime_type, &attachment.data).await?;
    Ok(slot.get.url)
}

#[allow(clippy::too_many_arguments)]
async fn send_iq_request(
    client: &mut tokio_xmpp::Client,
    to: Option<xmpp_parsers::jid::Jid>,
    request: tokio_xmpp::IqRequest,
    tx: &tokio::sync::mpsc::Sender<IncomingMessage>,
    config: &XmppConfig,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
    omemo: &Arc<OmemoManager>,
    muc_participants: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    encrypted_room_states: &Arc<RwLock<HashMap<String, EncryptedRoomState>>>,
    pairing_store: &PairingStore,
    outbound_tx: &mpsc::Sender<OutboundMessage>,
) -> Result<Option<Element>, ChannelError> {
    let request_id = Uuid::new_v4().to_string();
    let iq = build_iq_request(request_id.clone(), to, request);
    client
        .send_stanza(tokio_xmpp::Stanza::Iq(iq))
        .await
        .map_err(|err| ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: format!("XMPP IQ request failed: {err}"),
        })?;

    let deadline = tokio::time::sleep(std::time::Duration::from_secs(OMEMO_SEND_TIMEOUT_SECS));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => {
                return Err(ChannelError::SendFailed {
                    name: "xmpp".into(),
                    reason: "timed out waiting for XMPP IQ response".into(),
                });
            }
            event = client.next() => {
                match event {
                    Some(tokio_xmpp::Event::Online { .. }) => {}
                    Some(tokio_xmpp::Event::Stanza(stanza)) => {
                        if let tokio_xmpp::Stanza::Iq(iq) = &stanza
                            && let Some(response) = matching_iq_response(iq.clone(), &request_id) {
                                return response;
                            }
                        process_stanza(
                            client,
                            stanza,
                            tx,
                            config,
                            reply_targets,
                            omemo,
                            muc_participants,
                            encrypted_room_states,
                            pairing_store,
                            outbound_tx,
                        )
                        .await?;
                    }
                    Some(tokio_xmpp::Event::Disconnected(reason)) => {
                        return Err(ChannelError::SendFailed {
                            name: "xmpp".into(),
                            reason: format!("XMPP disconnected while waiting for IQ response: {:?}", reason),
                        });
                    }
                    None => {
                        return Err(ChannelError::SendFailed {
                            name: "xmpp".into(),
                            reason: "XMPP stream ended while waiting for IQ response".into(),
                        });
                    }
                }
            }
        }
    }
}

fn store_hint_element() -> Element {
    "<store xmlns='urn:xmpp:hints'/>"
        .parse::<Element>()
        .expect("static store hint XML is valid")
}

fn metadata_is_groupchat(metadata: &serde_json::Value) -> bool {
    metadata.get("xmpp_type").and_then(|v| v.as_str()) == Some("groupchat")
}

fn xmpp_target_from_metadata(metadata: &serde_json::Value) -> Option<String> {
    metadata
        .get("xmpp_target")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| {
            metadata
                .get("xmpp_room")
                .and_then(|value| value.as_str())
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            metadata
                .get("xmpp_from")
                .and_then(|value| value.as_str())
                .map(ToOwned::to_owned)
        })
}

fn xmpp_sender_device_id_from_metadata(metadata: &serde_json::Value) -> Option<u32> {
    metadata
        .get("xmpp_sender_device_id")
        .and_then(|value| value.as_u64())
        .and_then(|value| u32::try_from(value).ok())
}

fn jid_resource(jid: &str) -> Option<&str> {
    jid.split_once('/')
        .map(|(_, resource)| resource)
        .filter(|resource| !resource.is_empty())
}

/// Find an OMEMO `<encrypted>` element in the message's extension payloads.
///
/// Returns the element only when its namespace routes to the legacy stack.
/// An `<encrypted>` element in any other namespace is reported separately by
/// [`find_foreign_omemo_payload`] so the caller refuses it rather than
/// treating the message as plaintext.
fn find_omemo_payload(
    payloads: &[tokio_xmpp::minidom::Element],
) -> Option<&tokio_xmpp::minidom::Element> {
    payloads.iter().find(|p| {
        p.name() == "encrypted"
            && pq::route_encrypted_namespace(&p.ns()) == pq::EncryptedRoute::Legacy
    })
}

/// Find an `<encrypted>` element whose namespace this path must not process.
fn find_foreign_omemo_payload(
    payloads: &[tokio_xmpp::minidom::Element],
) -> Option<&tokio_xmpp::minidom::Element> {
    payloads.iter().find(|p| {
        p.name() == "encrypted"
            && pq::route_encrypted_namespace(&p.ns()) == pq::EncryptedRoute::Unsupported
    })
}

/// Extract plain text body from an xmpp-parsers Message.
fn extract_body_from_message(msg: &xmpp_parsers::message::Message) -> Option<String> {
    if let Some(body) = msg.bodies.get("").filter(|b| !b.is_empty()) {
        return Some(body.clone());
    }
    msg.bodies.values().find(|b| !b.is_empty()).cloned()
}

/// Result of inbound attachment extraction.
struct InboundAttachmentExtraction {
    /// Attachments that downloaded (and decrypted) successfully.
    attachments: Vec<IncomingAttachment>,
    /// Every attachment URL recognized in the stanza, including ones whose
    /// download failed. A failed `aesgcm://` URL still carries the XEP-0454
    /// key fragment and a failed OOB URL can carry signed query credentials,
    /// so callers must strip these from message content — not just the URLs
    /// of successful downloads — before the text reaches the model or
    /// persisted history.
    recognized_urls: Vec<String>,
    /// Too many URLs to strip with bounded work. Callers must clear content.
    clear_body: bool,
}

struct InboundAttachmentUrls {
    downloads: Vec<(String, Option<String>)>,
    recognized: Vec<String>,
    clear_body: bool,
}

async fn await_with_deadline<T>(
    duration: Duration,
    future: impl Future<Output = T>,
    operation: &str,
) -> Result<T, String> {
    tokio::time::timeout(duration, future)
        .await
        .map_err(|_| format!("{operation} timed out after {}s", duration.as_secs()))
}

async fn run_inbound_attachment_worker(
    mut jobs: mpsc::Receiver<InboundAttachmentJob>,
    tx: mpsc::Sender<IncomingMessage>,
    reply_targets: Arc<RwLock<LruCache<Uuid, String>>>,
) {
    while let Some(job) = jobs.recv().await {
        deliver_inbound_attachment_job(job, &tx, &reply_targets).await;
    }
}

async fn queue_or_deliver_inbound_job(
    jobs: &mpsc::Sender<InboundAttachmentJob>,
    job: InboundAttachmentJob,
    tx: &mpsc::Sender<IncomingMessage>,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
) {
    match jobs.try_send(job) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(job)) => {
            tracing::warn!(
                capacity = INBOUND_ATTACHMENT_QUEUE_CAPACITY,
                "XMPP inbound attachment queue full; delivering without downloads"
            );
            deliver_inbound_job_without_downloads(job, tx, reply_targets).await;
        }
        Err(mpsc::error::TrySendError::Closed(job)) => {
            tracing::warn!("XMPP inbound attachment worker stopped; delivering without downloads");
            deliver_inbound_job_without_downloads(job, tx, reply_targets).await;
        }
    }
}

async fn deliver_inbound_attachment_job(
    mut job: InboundAttachmentJob,
    tx: &mpsc::Sender<IncomingMessage>,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
) {
    let extraction = extract_inbound_attachments(&job.payloads, &job.incoming.content).await;
    // Strip every recognized attachment URL (successful download or not) so
    // key-bearing `aesgcm://` URLs never survive into content.
    if extraction.clear_body {
        job.incoming.content.clear();
    } else {
        job.incoming.content =
            strip_attachment_urls(job.incoming.content, &extraction.recognized_urls);
    }
    job.incoming.attachments = extraction.attachments;

    reply_targets
        .write()
        .await
        .put(job.incoming.id, job.target_jid);
    if tx.send(job.incoming).await.is_err() {
        tracing::warn!("XMPP message stream receiver dropped");
    }
}

async fn deliver_inbound_job_without_downloads(
    mut job: InboundAttachmentJob,
    tx: &mpsc::Sender<IncomingMessage>,
    reply_targets: &Arc<RwLock<LruCache<Uuid, String>>>,
) {
    let urls = collect_inbound_attachment_urls(&job.payloads, &job.incoming.content);
    if urls.clear_body {
        job.incoming.content.clear();
    } else {
        job.incoming.content = strip_attachment_urls(job.incoming.content, &urls.recognized);
    }
    job.incoming.attachments.clear();

    reply_targets
        .write()
        .await
        .put(job.incoming.id, job.target_jid);
    if tx.send(job.incoming).await.is_err() {
        tracing::warn!("XMPP message stream receiver dropped");
    }
}

fn collect_inbound_attachment_urls(payloads: &[Element], body: &str) -> InboundAttachmentUrls {
    let mut downloads = collect_oob_urls(payloads, MAX_OOB_ATTACHMENTS + 1);
    if downloads.len() > MAX_OOB_ATTACHMENTS {
        tracing::warn!(
            max = MAX_OOB_ATTACHMENTS,
            "Too many attachment URLs in stanza; clearing body and skipping downloads"
        );
        return InboundAttachmentUrls {
            downloads: Vec::new(),
            recognized: Vec::new(),
            clear_body: true,
        };
    }

    let mut recognized_urls: Vec<String> = downloads.iter().map(|(url, _)| url.clone()).collect();
    let mut known: HashSet<String> = recognized_urls.iter().cloned().collect();

    for token in body
        .split_whitespace()
        .filter(|token| token.starts_with("aesgcm://"))
    {
        if known.contains(token) {
            continue;
        }
        if recognized_urls.len() == MAX_OOB_ATTACHMENTS {
            tracing::warn!(
                max = MAX_OOB_ATTACHMENTS,
                "Too many attachment URLs in stanza; clearing body and skipping downloads"
            );
            return InboundAttachmentUrls {
                downloads: Vec::new(),
                recognized: Vec::new(),
                clear_body: true,
            };
        }
        let url = token.to_string();
        known.insert(url.clone());
        downloads.push((url.clone(), None));
        recognized_urls.push(url);
    }

    InboundAttachmentUrls {
        downloads,
        recognized: recognized_urls,
        clear_body: false,
    }
}

/// Extract downloadable attachments referenced by an incoming message: OOB URLs
/// from the stanza payloads (XEP-0066) plus any `aesgcm://` (XEP-0454) URLs that
/// appear only in the decrypted body — some clients omit the cleartext OOB
/// element for encrypted files. Downloads (and decrypts) them and returns the
/// resulting attachments plus every recognized URL for content stripping.
async fn extract_inbound_attachments(
    payloads: &[Element],
    body: &str,
) -> InboundAttachmentExtraction {
    let urls = collect_inbound_attachment_urls(payloads, body);

    if urls.downloads.is_empty() {
        return InboundAttachmentExtraction {
            attachments: Vec::new(),
            recognized_urls: urls.recognized,
            clear_body: urls.clear_body,
        };
    }

    // Download up to MAX_CONCURRENT_OOB_DOWNLOADS files at once so a single slow
    // URL can't serialize the whole batch (and stall the client event loop) for
    // N * timeout. `buffered` keeps the results in stanza order. Each download
    // builds its own egress-policy-checked client (see
    // `policy_checked_download_client`).
    let downloads = futures::stream::iter(urls.downloads)
        .map(|(url, _desc)| {
            async move {
                match download_oob_file(&url).await {
                    Ok(attachment) => Some(attachment),
                    Err(e) => {
                        // The raw URL can carry an XEP-0454 key fragment or
                        // signed query credentials — log only a redacted form.
                        tracing::warn!(
                            url = %redact_url_for_log(&url),
                            "OOB file download failed: {}",
                            e
                        );
                        None
                    }
                }
            }
        })
        .buffered(MAX_CONCURRENT_OOB_DOWNLOADS)
        .filter_map(|opt| async move { opt })
        .collect::<Vec<_>>();
    let attachments = match await_with_deadline(
        Duration::from_secs(OOB_EXTRACTION_TIMEOUT_SECS),
        downloads,
        "inbound attachment extraction",
    )
    .await
    {
        Ok(attachments) => attachments,
        Err(error) => {
            tracing::warn!(%error, "XMPP inbound attachment extraction aborted");
            Vec::new()
        }
    };

    InboundAttachmentExtraction {
        attachments,
        recognized_urls: urls.recognized,
        clear_body: urls.clear_body,
    }
}

/// Format a reqwest error with its embedded URL removed — reqwest's Display
/// includes the request URL, which can carry signed query credentials that
/// must not reach logs or message content.
fn sanitize_reqwest_error(e: &reqwest::Error) -> String {
    let msg = e.to_string();
    match e.url() {
        Some(url) => msg.replace(url.as_str(), "<redacted-url>"),
        None => msg,
    }
}

/// Render a URL safe for logging: scheme and host only. Userinfo, path, query,
/// and — critically for `aesgcm://` (XEP-0454) — the key-bearing fragment are
/// all dropped.
fn redact_url_for_log(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
        Ok(url) => {
            let mut out = format!("{}://", url.scheme());
            match url.host_str() {
                Some(host) => out.push_str(host),
                None => out.push_str("<no-host>"),
            }
            if let Some(port) = url.port() {
                out.push_str(&format!(":{port}"));
            }
            out.push_str("/<redacted>");
            out
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

/// `ALLOW_PRIVATE_IPS=1` opts XMPP attachment fetches out of the public-IP
/// requirement and permits plain `http` for local-dev / private-network harnesses.
fn allow_private_attachment_ips() -> bool {
    std::env::var("ALLOW_PRIVATE_IPS").ok().as_deref() == Some("1")
}

/// Validate a sender-supplied attachment URL against the egress policy and
/// build an HTTP client for the fetch. Guards against SSRF from admitted but
/// untrusted XMPP peers:
///
/// - only `https` URLs without embedded credentials are accepted
///   (`aesgcm://` callers pass their derived `https://` fetch URL); plain
///   `http` requires `allow_private` (local-dev opt-in)
/// - the hostname is resolved up front and every candidate address must be a
///   globally routable unicast IP; the client is pinned to those validated
///   addresses so a DNS rebind between validation and connect can't swap in
///   an internal address
/// - redirects are disabled and environment proxies ignored, so an initially
///   innocent URL can't be retargeted at internal services and ambient proxy
///   config can't reroute the fetch
async fn policy_checked_download_client(
    url: &str,
    allow_private: bool,
) -> Result<reqwest::Client, String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("invalid attachment URL: {e}"))?;
    match parsed.scheme() {
        "https" => {}
        "http" if allow_private => {}
        scheme => {
            return Err(format!(
                "attachment URL scheme {scheme:?} rejected (https required)"
            ));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("attachment URLs with embedded credentials are rejected".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "attachment URL has no host".to_string())?
        .to_string();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| "attachment URL has no usable port".to_string())?;

    let resolved = await_with_deadline(
        Duration::from_secs(OOB_DNS_TIMEOUT_SECS),
        tokio::net::lookup_host((host.as_str(), port)),
        "attachment DNS resolution",
    )
    .await?;
    let addrs: Vec<std::net::SocketAddr> = resolved
        .map_err(|e| format!("failed to resolve attachment host: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err("attachment host resolved to no addresses".to_string());
    }
    if !allow_private && addrs.iter().any(|a| !is_public_attachment_ip(a.ip())) {
        return Err("attachment host resolves to a non-public address".to_string());
    }

    crate::net::tls_kex::observed_client_builder()
        .timeout(Duration::from_secs(OOB_DOWNLOAD_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(&host, &addrs)
        .build()
        .map_err(|e| format!("failed to build attachment HTTP client: {e}"))
}

/// True only for globally routable unicast addresses. Loopback, private,
/// link-local, carrier-grade NAT, unique-local, unspecified, broadcast, and
/// multicast addresses (including IPv4-mapped IPv6 forms) are not acceptable
/// attachment destinations.
fn is_public_attachment_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            // 100.64.0.0/10 carrier-grade NAT (RFC 6598) is not covered by
            // Ipv4Addr::is_private.
            let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64;
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || is_cgnat)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_attachment_ip(IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            let is_unique_local = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
            let is_link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local
                || is_link_local)
        }
    }
}

/// Collect OOB URLs (with optional descriptions) from message payloads, capped
/// at `max` to bound the download work a single stanza can trigger.
fn collect_oob_urls(payloads: &[Element], max: usize) -> Vec<(String, Option<String>)> {
    payloads
        .iter()
        .filter_map(|p| Oob::try_from(p.clone()).ok())
        .map(|oob| (oob.url, oob.desc))
        .take(max)
        .collect()
}

/// Extract `aesgcm://` (XEP-0454) URLs from message text, capped at `max`.
///
/// Only the explicit encrypted-media scheme is collected — plain `https://`
/// links in a body are intentionally not auto-downloaded.
#[cfg(test)]
fn collect_aesgcm_urls(text: &str, max: usize) -> Vec<String> {
    text.split_whitespace()
        .filter(|tok| tok.starts_with("aesgcm://"))
        .map(|tok| tok.to_string())
        .take(max)
        .collect()
}

/// Remove every recognized attachment URL from `content`. Must be called with
/// all URLs recognized in the stanza — not only successfully downloaded ones —
/// so a failed `aesgcm://` download can't leave the key-bearing URL (or a
/// signed OOB query) in text that flows into model context and persisted
/// history.
fn strip_attachment_urls(mut content: String, urls: &[String]) -> String {
    for url in urls {
        content = content.replace(url.as_str(), "");
    }

    if content.trim().is_empty() {
        String::new()
    } else {
        content
    }
}

/// Derive a display filename from a URL's last path segment, stripping any query
/// or fragment. A missing extension is fine — the segment (e.g. an opaque
/// XEP-0363 UUID) is still a unique, useful name, which keeps distinct files
/// from colliding on a shared `oob-{filename}` storage key downstream.
fn filename_from_url(url: &str) -> Option<String> {
    url.rsplit('/')
        .next()
        .and_then(|s| s.split(['?', '#']).next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Read a byte stream into memory, aborting as soon as the accumulated size
/// exceeds `max`. Bounds peak memory to `max` + one chunk regardless of what
/// the server advertises in `Content-Length`.
async fn read_capped_body<S, B, E>(stream: S, max: u64) -> Result<Vec<u8>, String>
where
    S: futures::Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut stream = std::pin::pin!(stream);
    let mut data: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("Failed to read response body: {e}"))?;
        let chunk = chunk.as_ref();
        if data.len() as u64 + chunk.len() as u64 > max {
            return Err(format!("File too large: exceeds {max} bytes"));
        }
        data.extend_from_slice(chunk);
    }
    Ok(data)
}

/// Download a single file from an OOB URL and return as an IncomingAttachment.
///
/// `aesgcm://` (XEP-0454) URLs are fetched over https and AES-256-GCM-decrypted;
/// every other URL is downloaded as-is. All fetches go through
/// `policy_checked_download_client` (SSRF/egress policy).
async fn download_oob_file(url: &str) -> Result<IncomingAttachment, String> {
    if url.starts_with("aesgcm://") {
        return download_aesgcm_file(url).await;
    }

    let client = policy_checked_download_client(url, allow_private_attachment_ips()).await?;
    let response = crate::net::tls_kex::send_observed(client.get(url))
        .await
        .map_err(|e| format!("HTTP GET failed: {}", sanitize_reqwest_error(&e)))?;

    if !response.status().is_success() {
        return Err(format!("HTTP {} from OOB URL", response.status()));
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();

    let content_length = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    if let Some(len) = content_length
        && len > OOB_MAX_FILE_SIZE
    {
        return Err(format!(
            "File too large: {len} bytes (max {OOB_MAX_FILE_SIZE})"
        ));
    }

    // Enforce the size cap *while* streaming so a missing or understated
    // Content-Length can't make us buffer an unbounded body into memory.
    let data = read_capped_body(response.bytes_stream(), OOB_MAX_FILE_SIZE).await?;

    let mime_type = content_type
        .split(';')
        .next()
        .unwrap_or("application/octet-stream")
        .trim();
    let filename = filename_from_url(url);

    Ok(IncomingAttachment {
        id: Uuid::new_v4().to_string(),
        kind: AttachmentKind::from_mime_type(mime_type),
        mime_type: mime_type.to_string(),
        filename,
        size_bytes: Some(data.len() as u64),
        source_url: Some(url.to_string()),
        storage_key: None,
        extracted_text: None,
        data,
        duration_secs: None,
    })
}

/// Download and AES-256-GCM-decrypt an `aesgcm://` (XEP-0454) media URL.
async fn download_aesgcm_file(url: &str) -> Result<IncomingAttachment, String> {
    let (https_url, iv, key) = parse_aesgcm_url(url)?;
    // Encryption of the payload does not remove the SSRF capability of the
    // sender-chosen fetch URL — the same egress policy applies.
    let client = policy_checked_download_client(&https_url, allow_private_attachment_ips()).await?;

    let response = crate::net::tls_kex::send_observed(client.get(&https_url))
        .await
        .map_err(|e| format!("HTTP GET failed: {}", sanitize_reqwest_error(&e)))?;
    if !response.status().is_success() {
        return Err(format!("HTTP {} from aesgcm URL", response.status()));
    }
    if let Some(len) = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        && len > OOB_MAX_FILE_SIZE
    {
        return Err(format!(
            "File too large: {len} bytes (max {OOB_MAX_FILE_SIZE})"
        ));
    }

    let ciphertext = read_capped_body(response.bytes_stream(), OOB_MAX_FILE_SIZE).await?;
    let data = decrypt_aesgcm(&ciphertext, &iv, &key)?;

    // The server stores ciphertext, so its Content-Type is unreliable — infer
    // the type from the filename in the URL path instead.
    let filename = filename_from_url(&https_url);
    let mime_type = mime_guess::from_path(filename.as_deref().unwrap_or(""))
        .first_or_octet_stream()
        .essence_str()
        .to_string();

    Ok(IncomingAttachment {
        id: Uuid::new_v4().to_string(),
        kind: AttachmentKind::from_mime_type(&mime_type),
        mime_type,
        filename,
        size_bytes: Some(data.len() as u64),
        // Keep the original aesgcm:// URL so body deduplication matches.
        source_url: Some(url.to_string()),
        storage_key: None,
        extracted_text: None,
        data,
        duration_secs: None,
    })
}

/// Parse an `aesgcm://` (XEP-0454) URL into its https fetch URL, IV, and key.
///
/// Format: `aesgcm://<host>/<path>#<hex(IV ‖ key)>` where the key is the last
/// 32 bytes and the IV is the remainder (12 or 16 bytes).
fn parse_aesgcm_url(url: &str) -> Result<(String, Vec<u8>, Vec<u8>), String> {
    let rest = url
        .strip_prefix("aesgcm://")
        .ok_or_else(|| "not an aesgcm:// URL".to_string())?;
    let (location, fragment) = rest
        .split_once('#')
        .ok_or_else(|| "aesgcm:// URL missing key fragment".to_string())?;
    if location.is_empty() {
        return Err("aesgcm:// URL missing host/path".to_string());
    }
    let key_material =
        hex::decode(fragment).map_err(|e| format!("invalid aesgcm key fragment: {e}"))?;
    let iv_len = key_material
        .len()
        .checked_sub(32)
        .ok_or_else(|| "aesgcm key material shorter than the 32-byte key".to_string())?;
    if iv_len != 12 && iv_len != 16 {
        return Err(format!(
            "unexpected aesgcm IV length {iv_len} (expected 12 or 16)"
        ));
    }
    let (iv, key) = key_material.split_at(iv_len);
    Ok((format!("https://{location}"), iv.to_vec(), key.to_vec()))
}

/// AES-256-GCM-decrypt XEP-0454 media. Supports the standard 12-byte IV and the
/// legacy 16-byte IV; the ciphertext carries the 16-byte GCM tag appended.
fn decrypt_aesgcm(ciphertext: &[u8], iv: &[u8], key: &[u8]) -> Result<Vec<u8>, String> {
    use aes_gcm::aead::Aead;
    use aes_gcm::aead::generic_array::GenericArray;
    use aes_gcm::{Aes256Gcm, KeyInit};

    if key.len() != 32 {
        return Err(format!("aesgcm key must be 32 bytes, got {}", key.len()));
    }
    let failed = || "aesgcm decryption failed (bad key/IV or corrupt data)".to_string();
    match iv.len() {
        12 => {
            let cipher =
                Aes256Gcm::new_from_slice(key).map_err(|e| format!("aesgcm init failed: {e}"))?;
            cipher
                .decrypt(GenericArray::from_slice(iv), ciphertext)
                .map_err(|_| failed())
        }
        16 => {
            type Aes256GcmIv16 = aes_gcm::AesGcm<aes_gcm::aes::Aes256, aes_gcm::aead::consts::U16>;
            let cipher = Aes256GcmIv16::new_from_slice(key)
                .map_err(|e| format!("aesgcm init failed: {e}"))?;
            cipher
                .decrypt(GenericArray::from_slice(iv), ciphertext)
                .map_err(|_| failed())
        }
        n => Err(format!(
            "unsupported aesgcm IV length {n} (expected 12 or 16)"
        )),
    }
}

#[cfg(test)]
fn extract_sid(encrypted_xml: &str) -> Option<u32> {
    for pat_prefix in &["sid='", "sid=\""] {
        if let Some(pos) = encrypted_xml.find(pat_prefix) {
            let start = pos + pat_prefix.len();
            let quote_char = if pat_prefix.ends_with('\'') {
                '\''
            } else {
                '"'
            };
            let end = encrypted_xml[start..].find(quote_char)?;
            return encrypted_xml[start..start + end].parse().ok();
        }
    }
    None
}

#[cfg(test)]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use secrecy::SecretString;
    use tempfile::TempDir;

    use super::*;
    use crate::testing::pairing_diagnostics::{self, DiagnosticCapture};

    #[test]
    fn test_xml_escape() {
        assert_eq!(xml_escape("a&b<c>d"), "a&amp;b&lt;c&gt;d");
    }

    #[test]
    fn test_extract_sid() {
        assert_eq!(extract_sid("<header sid='12345'>"), Some(12345));
        assert_eq!(extract_sid("<header sid=\"99\">"), Some(99));
        assert_eq!(extract_sid("<header>"), None);
    }

    #[test]
    fn test_extract_body_from_message_empty() {
        let msg = xmpp_parsers::message::Message::chat(None);
        assert!(extract_body_from_message(&msg).is_none());
    }

    #[test]
    fn test_extract_body_from_message() {
        use xmpp_parsers::message::Lang;
        let msg = xmpp_parsers::message::Message::chat(None)
            .with_body(Lang::from(""), "Hello world".to_string());
        assert_eq!(
            extract_body_from_message(&msg).as_deref(),
            Some("Hello world")
        );
    }

    #[test]
    fn omemo_lookup_errors_can_fallback_to_plaintext_dm() {
        use xmpp_parsers::jid::Jid;

        let mut config = test_config();
        config.allow_plaintext_fallback = true;
        let to_jid = "alice@example.com/phone".parse::<Jid>().expect("valid jid");
        let err = ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: "timed out waiting for XMPP IQ response".into(),
        };

        let stanza = maybe_fallback_plaintext_dm(
            &config,
            &to_jid,
            "hello",
            "alice@example.com",
            "recipient_devices",
            &err,
            pq::OmemoKexPolicy::HybridFirst,
        )
        .expect("plaintext fallback stanza");

        assert_eq!(stanza.type_, MessageType::Chat);
        assert_eq!(extract_body_from_message(&stanza).as_deref(), Some("hello"));
    }

    #[test]
    fn omemo_publish_errors_can_fallback_to_plaintext_dm() {
        use xmpp_parsers::jid::Jid;

        let mut config = test_config();
        config.allow_plaintext_fallback = true;
        let to_jid = "alice@example.com/phone".parse::<Jid>().expect("valid jid");
        let err = ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: "XMPP IQ returned error: conflict".into(),
        };

        let stanza = maybe_fallback_plaintext_dm(
            &config,
            &to_jid,
            "hello",
            "alice@example.com",
            "local_publish",
            &err,
            pq::OmemoKexPolicy::HybridFirst,
        )
        .expect("plaintext fallback stanza");

        assert_eq!(stanza.type_, MessageType::Chat);
        assert_eq!(extract_body_from_message(&stanza).as_deref(), Some("hello"));
    }

    #[test]
    fn omemo_lookup_errors_do_not_fallback_when_disabled() {
        use xmpp_parsers::jid::Jid;

        let mut config = test_config();
        config.allow_plaintext_fallback = false;
        let to_jid = "alice@example.com/phone".parse::<Jid>().expect("valid jid");
        let err = ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: "timed out waiting for XMPP IQ response".into(),
        };

        let stanza = maybe_fallback_plaintext_dm(
            &config,
            &to_jid,
            "hello",
            "alice@example.com",
            "recipient_devices",
            &err,
            pq::OmemoKexPolicy::HybridFirst,
        );

        assert!(stanza.is_none());
    }

    /// The regression this pass exists for: the channel setting says plaintext
    /// fallback is allowed, but `hybrid-required` must still refuse it. These
    /// sites run before `OmemoManager::encrypt`, so its G4 classification never
    /// sees the attempt.
    #[test]
    fn hybrid_required_refuses_plaintext_fallback_even_when_channel_allows_it() {
        use xmpp_parsers::jid::Jid;

        let mut config = test_config();
        config.allow_plaintext_fallback = true;
        let to_jid = "alice@example.com/phone".parse::<Jid>().expect("valid jid");
        let err = ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: "timed out waiting for XMPP IQ response".into(),
        };

        for phase in ["local_publish", "recipient_devices", "own_devices"] {
            let stanza = maybe_fallback_plaintext_dm(
                &config,
                &to_jid,
                "hello",
                "alice@example.com",
                phase,
                &err,
                pq::OmemoKexPolicy::HybridRequired,
            );
            assert!(
                stanza.is_none(),
                "{phase} must not produce a plaintext DM under hybrid-required"
            );
        }
    }

    /// `classical-only` is the documented migration escape hatch, so it must
    /// keep deferring to the channel setting rather than refusing.
    ///
    /// This exercises the real empty-recipient-list branch
    /// ([`no_recipients_plaintext_dm`]), not [`maybe_fallback_plaintext_dm`]
    /// with a `no_recipients` label: that helper takes an existing error, while
    /// the branch it was standing in for has none and builds its own.
    #[test]
    fn empty_recipient_list_still_honours_the_channel_fallback_setting() {
        use xmpp_parsers::jid::Jid;

        let mut config = test_config();
        config.allow_plaintext_fallback = true;
        let to_jid = "alice@example.com/phone".parse::<Jid>().expect("valid jid");

        for policy in [
            pq::OmemoKexPolicy::HybridFirst,
            pq::OmemoKexPolicy::ClassicalOnly,
        ] {
            let stanza = no_recipients_plaintext_dm(
                &config,
                to_jid.clone(),
                "hello".to_string(),
                "alice@example.com",
                policy,
            )
            .unwrap_or_else(|err| panic!("{policy} must keep the channel fallback: {err}"))
            .expect("a plaintext DM stanza");

            assert_eq!(extract_body_from_message(&stanza).as_deref(), Some("hello"));
        }
    }

    /// The empty-recipient-list branch is a separate send-path site: no error
    /// exists, so it cannot go through [`maybe_fallback_plaintext_dm`], and
    /// `encrypt` is never reached. `hybrid-required` must still refuse it.
    #[test]
    fn empty_recipient_list_is_refused_under_hybrid_required() {
        use xmpp_parsers::jid::Jid;

        let mut config = test_config();
        config.allow_plaintext_fallback = true;
        let to_jid = "alice@example.com/phone".parse::<Jid>().expect("valid jid");

        let result = no_recipients_plaintext_dm(
            &config,
            to_jid,
            "hello".to_string(),
            "alice@example.com",
            pq::OmemoKexPolicy::HybridRequired,
        );

        assert!(
            matches!(result, Err(ChannelError::SendFailed { .. })),
            "an empty recipient list must not become a plaintext DM under hybrid-required"
        );
    }

    /// With the channel setting disabled, the empty-recipient-list branch must
    /// fail closed under every policy, including `classical-only`.
    #[test]
    fn empty_recipient_list_is_refused_when_the_channel_disables_fallback() {
        use xmpp_parsers::jid::Jid;

        let mut config = test_config();
        config.allow_plaintext_fallback = false;
        let to_jid = "alice@example.com/phone".parse::<Jid>().expect("valid jid");

        for policy in [
            pq::OmemoKexPolicy::HybridFirst,
            pq::OmemoKexPolicy::HybridRequired,
            pq::OmemoKexPolicy::ClassicalOnly,
        ] {
            let result = no_recipients_plaintext_dm(
                &config,
                to_jid.clone(),
                "hello".to_string(),
                "alice@example.com",
                policy,
            );

            assert!(
                matches!(result, Err(ChannelError::SendFailed { .. })),
                "{policy} must not produce a plaintext DM when the channel disables fallback"
            );
        }
    }

    #[test]
    fn initial_presence_is_available() {
        let presence = build_initial_presence();
        assert_eq!(presence.type_, PresenceType::None);
        assert!(presence.from.is_none());
        assert!(presence.to.is_none());
        // Presence advertises XEP-0115 entity caps whose ver matches our disco#info.
        assert_eq!(presence.payloads.len(), 1);
        let caps = Caps::try_from(presence.payloads[0].clone()).expect("caps payload");
        assert_eq!(caps.node, CAPS_NODE);
        let expected = caps::hash_caps(&caps::compute_disco(&lunarwing_disco_info()), Algo::Sha_1)
            .expect("caps hash");
        assert!(matches!(caps.hash, Algo::Sha_1));
        assert_eq!(caps.ver, expected.hash);
    }

    #[test]
    fn default_muc_nick_prefers_bound_resource() {
        let jid = "bot@example.com/pixel8pro"
            .parse::<xmpp_parsers::jid::Jid>()
            .expect("valid jid");
        assert_eq!(default_muc_nick(&jid), "pixel8pro");

        let bare = "bot@example.com"
            .parse::<xmpp_parsers::jid::Jid>()
            .expect("valid bare jid");
        assert_eq!(default_muc_nick(&bare), "bot");
    }

    #[test]
    fn muc_join_presence_targets_room_nick_and_requests_no_history() {
        let presence = build_muc_join_presence("room@conference.example.com", "lunarwing", 0)
            .expect("valid room join presence");

        assert_eq!(presence.type_, PresenceType::None);
        assert_eq!(
            presence.to.as_ref().map(ToString::to_string).as_deref(),
            Some("room@conference.example.com/lunarwing")
        );

        let muc = Muc::try_from(
            presence
                .payloads
                .first()
                .cloned()
                .expect("muc payload present"),
        )
        .expect("payload parses as muc");
        assert_eq!(muc.password, None);
        assert_eq!(muc.history.and_then(|h| h.maxstanzas), Some(0));
    }

    #[test]
    fn muc_join_presence_honors_configured_history_bound() {
        let presence = build_muc_join_presence("room@conference.example.com", "lunarwing", 3)
            .expect("valid room join presence");
        let muc = Muc::try_from(
            presence
                .payloads
                .first()
                .cloned()
                .expect("muc payload present"),
        )
        .expect("payload parses as muc");
        assert_eq!(muc.history.and_then(|history| history.maxstanzas), Some(3));
    }

    #[test]
    fn matching_iq_response_accepts_result_without_from() {
        let iq = Iq::Result {
            from: None,
            to: Some("alice@example.com".parse().expect("valid jid")),
            id: "abc123".to_string(),
            payload: None,
        };

        let response = matching_iq_response(iq, "abc123").expect("matching response");
        assert!(response.expect("successful iq").is_none());
    }

    #[test]
    fn matching_iq_response_ignores_other_ids() {
        let iq = Iq::Result {
            from: None,
            to: Some("alice@example.com".parse().expect("valid jid")),
            id: "other".to_string(),
            payload: None,
        };

        assert!(matching_iq_response(iq, "abc123").is_none());
    }

    #[test]
    fn build_iq_reply_answers_disco_info_with_identity_and_features() {
        let iq = Iq::Get {
            from: Some("alice@example.com/dino".parse().expect("valid jid")),
            to: Some("summer@example.com".parse().expect("valid jid")),
            id: "disco1".to_string(),
            payload: DiscoInfoQuery { node: None }.into(),
        };
        match build_iq_reply(&iq).expect("disco#info gets a reply") {
            Iq::Result {
                id, to, payload, ..
            } => {
                assert_eq!(id, "disco1");
                assert_eq!(to, Some("alice@example.com/dino".parse().expect("jid")));
                let result = DiscoInfoResult::try_from(payload.expect("payload"))
                    .expect("valid disco#info result");
                assert!(result.identities.iter().any(|i| i.category == "client"));
                let vars: Vec<&str> = result.features.iter().map(String::as_str).collect();
                assert!(vars.contains(&ns::DISCO_INFO));
                assert!(vars.contains(&ns::OOB));
            }
            _ => panic!("expected an iq result for disco#info"),
        }
    }

    /// The caps node a peer would read off our presence: `node#base64(ver)`,
    /// built from the real presence payload rather than from the production
    /// helper it is checked against.
    fn advertised_node_from_presence() -> String {
        let presence = build_initial_presence();
        let caps = Caps::try_from(presence.payloads[0].clone()).expect("caps payload");
        let ver = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &caps.ver);
        format!("{}#{ver}", caps.node)
    }

    /// The `ver` our presence advertises, for recomputing from a result.
    fn advertised_ver_from_presence() -> Vec<u8> {
        let presence = build_initial_presence();
        Caps::try_from(presence.payloads[0].clone())
            .expect("caps payload")
            .ver
    }

    fn disco_info_get(node: Option<&str>) -> Iq {
        Iq::Get {
            from: Some("alice@example.com/dino".parse().expect("valid jid")),
            to: Some("summer@example.com".parse().expect("valid jid")),
            id: "disco-node".to_string(),
            payload: DiscoInfoQuery {
                node: node.map(str::to_string),
            }
            .into(),
        }
    }

    fn requester_jid() -> xmpp_parsers::jid::Jid {
        "alice@example.com/dino".parse().expect("valid jid")
    }

    /// A peer that asks for the exact `node#ver` it saw in presence must get
    /// that exact node back (XEP-0030 §3.2 / XEP-0115 §6.2), with the same
    /// identity and features presence advertised and a `ver` that still
    /// recomputes from the actual result.
    #[test]
    fn disco_info_result_mirrors_the_requested_advertised_node() {
        let node = advertised_node_from_presence();
        let reply = build_iq_reply(&disco_info_get(Some(&node))).expect("disco#info gets a reply");

        match reply {
            Iq::Result {
                id, to, payload, ..
            } => {
                assert_eq!(id, "disco-node");
                assert_eq!(to, Some(requester_jid()));
                let result = DiscoInfoResult::try_from(payload.expect("payload"))
                    .expect("valid disco#info result");
                assert_eq!(result.node.as_deref(), Some(node.as_str()));

                let advertised = lunarwing_disco_info();
                assert_eq!(result.identities, advertised.identities);
                assert_eq!(result.features, advertised.features);

                let recomputed =
                    caps::hash_caps(&caps::compute_disco(&result), Algo::Sha_1).expect("caps hash");
                assert_eq!(recomputed.hash, advertised_ver_from_presence());
            }
            _ => panic!("expected an iq result mirroring the requested node"),
        }
    }

    /// The node-less control: a request without a node still gets a node-less
    /// result carrying the same identity and feature set.
    #[test]
    fn disco_info_result_stays_node_less_for_a_node_less_request() {
        let reply = build_iq_reply(&disco_info_get(None)).expect("disco#info gets a reply");

        match reply {
            Iq::Result {
                id, to, payload, ..
            } => {
                assert_eq!(id, "disco-node");
                assert_eq!(to, Some(requester_jid()));
                let result = DiscoInfoResult::try_from(payload.expect("payload"))
                    .expect("valid disco#info result");
                assert!(result.node.is_none());

                let advertised = lunarwing_disco_info();
                assert_eq!(result.identities, advertised.identities);
                assert_eq!(result.features, advertised.features);

                let recomputed =
                    caps::hash_caps(&caps::compute_disco(&result), Algo::Sha_1).expect("caps hash");
                assert_eq!(recomputed.hash, advertised_ver_from_presence());
            }
            _ => panic!("expected a node-less iq result"),
        }
    }

    /// A node we do not advertise is a different item: it must never be
    /// answered with a successful result for this entity's node.
    #[test]
    fn disco_info_refuses_a_node_we_do_not_advertise() {
        let advertised = advertised_node_from_presence();
        let wrong_ver = advertised
            .split_once('#')
            .map(|(node, _)| format!("{node}#AAAAAAAAAAAAAAAAAAAAAAAAAAA="))
            .expect("advertised node carries a ver");
        let foreign = "https://example.com/other#deadbeef".to_string();

        for unknown in [CAPS_NODE.to_string(), wrong_ver, foreign] {
            let reply = build_iq_reply(&disco_info_get(Some(unknown.as_str())))
                .expect("unknown node gets a reply");
            match reply {
                Iq::Error { id, to, error, .. } => {
                    assert_eq!(id, "disco-node");
                    assert_eq!(to, Some(requester_jid()));
                    assert!(matches!(error.type_, ErrorType::Cancel));
                    assert!(matches!(
                        error.defined_condition,
                        DefinedCondition::ItemNotFound
                    ));
                }
                _ => panic!("unknown node {unknown} must not get a successful result"),
            }
        }
    }

    /// The discovery half of G3: `disco#info` must advertise the OMEMO
    /// namespace this daemon can actually receive, and must not advertise any
    /// post-quantum capability it cannot honour.
    #[test]
    fn disco_info_advertises_the_routable_omemo_namespace_and_no_post_quantum_claim() {
        let result = lunarwing_disco_info();
        let features: Vec<&str> = result.features.iter().map(String::as_str).collect();

        assert!(features.contains(&ns::LEGACY_OMEMO));
        assert!(features.contains(&pq::WIRE_NAMESPACE));

        // The advertised OMEMO namespace must be one the receive path routes
        // to the legacy stack rather than refusing.
        assert_eq!(
            pq::route_encrypted_namespace(pq::WIRE_NAMESPACE),
            pq::EncryptedRoute::Legacy
        );

        // No post-quantum namespace is advertised, and none can be while
        // `OFFERS_POST_QUANTUM` is false.
        assert!(!pq::advertises_post_quantum_omemo());
        for forbidden in [
            "urn:monocles:omemo-pq:1",
            "urn:lunarwing:omemo-pq:1",
            "urn:xmpp:omemo:2",
        ] {
            assert!(
                !features.contains(&forbidden),
                "disco#info must not advertise {forbidden}"
            );
        }
    }

    #[test]
    fn build_iq_reply_answers_ping_with_empty_result() {
        let iq = Iq::Get {
            from: Some("alice@example.com".parse().expect("valid jid")),
            to: None,
            id: "ping1".to_string(),
            payload: "<ping xmlns='urn:xmpp:ping'/>"
                .parse()
                .expect("ping element"),
        };
        match build_iq_reply(&iq).expect("ping gets a reply") {
            Iq::Result { id, payload, .. } => {
                assert_eq!(id, "ping1");
                assert!(payload.is_none());
            }
            _ => panic!("expected an empty iq result for ping"),
        }
    }

    #[test]
    fn build_iq_reply_rejects_unknown_get_and_set_with_service_unavailable() {
        let unknown_get = Iq::Get {
            from: Some("alice@example.com".parse().expect("valid jid")),
            to: None,
            id: "g1".to_string(),
            payload: "<query xmlns='jabber:iq:version'/>"
                .parse()
                .expect("element"),
        };
        let set = Iq::Set {
            from: Some("alice@example.com".parse().expect("valid jid")),
            to: None,
            id: "s1".to_string(),
            payload: "<query xmlns='jabber:iq:roster'/>"
                .parse()
                .expect("element"),
        };
        for iq in [unknown_get, set] {
            match build_iq_reply(&iq).expect("get/set gets a reply") {
                Iq::Error { error, .. } => {
                    assert!(matches!(error.type_, ErrorType::Cancel));
                    assert!(matches!(
                        error.defined_condition,
                        DefinedCondition::ServiceUnavailable
                    ));
                }
                _ => panic!("expected a service-unavailable error"),
            }
        }
    }

    #[test]
    fn build_iq_reply_ignores_responses() {
        let result = Iq::Result {
            from: None,
            to: None,
            id: "r1".to_string(),
            payload: None,
        };
        assert!(build_iq_reply(&result).is_none());
    }

    #[test]
    fn collect_oob_urls_caps_and_extracts() {
        let make = |u: &str| {
            format!("<x xmlns='jabber:x:oob'><url>{u}</url></x>")
                .parse::<Element>()
                .expect("oob element")
        };
        // A single OOB element yields its URL.
        let one = vec![make("https://example.com/file.png")];
        let urls = collect_oob_urls(&one, MAX_OOB_ATTACHMENTS);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].0, "https://example.com/file.png");
        // More than `max` OOB elements are capped (no unbounded download work).
        let many: Vec<Element> = (0..(MAX_OOB_ATTACHMENTS + 5))
            .map(|i| make(&format!("https://example.com/f{i}.bin")))
            .collect();
        let capped = collect_oob_urls(&many, MAX_OOB_ATTACHMENTS);
        assert_eq!(capped.len(), MAX_OOB_ATTACHMENTS);
    }

    #[tokio::test]
    async fn read_capped_body_enforces_limit() {
        // Under the cap: returns the concatenated bytes.
        let chunks: Vec<Result<Vec<u8>, String>> = vec![Ok(vec![1, 2, 3]), Ok(vec![4, 5])];
        let out = read_capped_body(futures::stream::iter(chunks), 10)
            .await
            .expect("under cap");
        assert_eq!(out, vec![1, 2, 3, 4, 5]);

        // Over the cap: aborts with an error (without buffering the whole body).
        let chunks: Vec<Result<Vec<u8>, String>> = vec![Ok(vec![0u8; 6]), Ok(vec![0u8; 6])];
        let err = read_capped_body(futures::stream::iter(chunks), 8)
            .await
            .expect_err("over cap");
        assert!(err.contains("too large"), "unexpected error: {err}");

        // A stream error propagates.
        let chunks: Vec<Result<Vec<u8>, String>> = vec![Err("boom".to_string())];
        let err = read_capped_body(futures::stream::iter(chunks), 10)
            .await
            .expect_err("stream error");
        assert!(err.contains("boom"), "unexpected error: {err}");
    }

    #[test]
    fn parse_aesgcm_url_extracts_https_iv_key() {
        // 12-byte IV (24 hex) + 32-byte key (64 hex).
        let url = format!(
            "aesgcm://up.example.com/abc/photo.jpg#{}{}",
            "0".repeat(24),
            "a".repeat(64)
        );
        let (https, iv, key) = parse_aesgcm_url(&url).expect("valid 12-byte IV url");
        assert_eq!(https, "https://up.example.com/abc/photo.jpg");
        assert_eq!(iv.len(), 12);
        assert_eq!(key.len(), 32);

        // 16-byte IV (32 hex) + key.
        let url16 = format!("aesgcm://h/p.bin#{}{}", "0".repeat(32), "a".repeat(64));
        let (_h, iv16, key16) = parse_aesgcm_url(&url16).expect("valid 16-byte IV url");
        assert_eq!(iv16.len(), 16);
        assert_eq!(key16.len(), 32);

        // Rejections: wrong scheme, missing fragment, bad hex, too-short material.
        assert!(parse_aesgcm_url("https://x/y.jpg#deadbeef").is_err());
        assert!(parse_aesgcm_url("aesgcm://h/p.jpg").is_err());
        assert!(parse_aesgcm_url("aesgcm://h/p.jpg#zzzz").is_err());
        assert!(parse_aesgcm_url(&format!("aesgcm://h/p#{}", "a".repeat(60))).is_err());
    }

    #[test]
    fn decrypt_aesgcm_roundtrip() {
        use aes_gcm::aead::Aead;
        use aes_gcm::aead::generic_array::GenericArray;
        use aes_gcm::{Aes256Gcm, KeyInit};

        let key = [7u8; 32];
        let iv = [3u8; 12];
        let plaintext = b"hello encrypted media";
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let ciphertext = cipher
            .encrypt(GenericArray::from_slice(&iv), plaintext.as_ref())
            .unwrap();

        let decrypted = decrypt_aesgcm(&ciphertext, &iv, &key).expect("decrypts");
        assert_eq!(decrypted, plaintext);

        // Tampered ciphertext fails the GCM tag check.
        let mut bad = ciphertext.clone();
        *bad.last_mut().unwrap() ^= 0xff;
        assert!(decrypt_aesgcm(&bad, &iv, &key).is_err());

        // Wrong key length is rejected.
        assert!(decrypt_aesgcm(&ciphertext, &iv, &[0u8; 16]).is_err());
    }

    #[test]
    fn collect_aesgcm_urls_filters_and_caps() {
        let text = "look aesgcm://h/a.jpg#aa and https://h/b.jpg then aesgcm://h/c.png#bb";
        assert_eq!(
            collect_aesgcm_urls(text, 10),
            vec![
                "aesgcm://h/a.jpg#aa".to_string(),
                "aesgcm://h/c.png#bb".to_string()
            ]
        );
        let many: String = (0..5).map(|i| format!("aesgcm://h/{i}.bin#xx ")).collect();
        assert_eq!(collect_aesgcm_urls(&many, 2).len(), 2);
    }

    #[test]
    fn strip_attachment_urls_removes_embedded_aesgcm_urls() {
        let url = "aesgcm://h/a.jpg#aa";
        let content = format!("check this out {url} thanks");
        let stripped = strip_attachment_urls(content, &[url.to_string()]);
        assert_eq!(stripped, "check this out  thanks");
    }

    #[test]
    fn strip_attachment_urls_clears_url_only_body() {
        let url = "aesgcm://h/a.jpg#aa";
        let stripped = strip_attachment_urls(url.to_string(), &[url.to_string()]);
        assert!(stripped.is_empty());
    }

    #[test]
    fn redact_url_for_log_drops_query_and_key_fragment() {
        let fragment = hex::encode([7u8; 44]);
        let aesgcm = format!("aesgcm://up.example.com/x/file.bin#{fragment}");
        let redacted = redact_url_for_log(&aesgcm);
        assert_eq!(redacted, "aesgcm://up.example.com/<redacted>");
        assert!(!redacted.contains(&fragment));

        let signed = "https://files.example.com/get?sig=secret-token&x=1";
        let redacted = redact_url_for_log(signed);
        assert!(!redacted.contains("secret-token"));
        assert!(!redacted.contains('?'));

        assert_eq!(redact_url_for_log("not a url"), "<invalid-url>");
    }

    #[tokio::test(start_paused = true)]
    async fn dns_deadline_times_out_paused_resolver() {
        let error = await_with_deadline(
            Duration::from_secs(OOB_DNS_TIMEOUT_SECS),
            std::future::pending::<()>(),
            "attachment DNS resolution",
        )
        .await
        .expect_err("paused resolver must time out");

        assert_eq!(error, "attachment DNS resolution timed out after 5s");
    }

    #[tokio::test(start_paused = true)]
    async fn extraction_deadline_times_out_paused_work() {
        let error = await_with_deadline(
            Duration::from_secs(OOB_EXTRACTION_TIMEOUT_SECS),
            std::future::pending::<()>(),
            "inbound attachment extraction",
        )
        .await
        .expect_err("paused extraction must time out");

        assert_eq!(error, "inbound attachment extraction timed out after 60s");
    }

    #[tokio::test]
    async fn saturated_attachment_queue_strips_url_and_delivers_without_download() {
        let (jobs_tx, mut jobs_rx) = mpsc::channel(1);
        jobs_tx
            .try_send(InboundAttachmentJob {
                payloads: Vec::new(),
                incoming: IncomingMessage::new("xmpp", "first@example.com", "first"),
                target_jid: "first@example.com".to_string(),
            })
            .expect("fill attachment queue");

        let fragment = hex::encode([7u8; 44]);
        let url = format!("aesgcm://files.invalid/file.bin#{fragment}");
        let job = InboundAttachmentJob {
            payloads: Vec::new(),
            incoming: IncomingMessage::new(
                "xmpp",
                "second@example.com",
                format!("before {url} after"),
            ),
            target_jid: "second@example.com".to_string(),
        };
        let (tx, mut rx) = mpsc::channel(1);
        let reply_targets = Arc::new(RwLock::new(LruCache::new(
            NonZeroUsize::new(2).expect("non-zero cache size"),
        )));

        queue_or_deliver_inbound_job(&jobs_tx, job, &tx, &reply_targets).await;

        let incoming = rx.recv().await.expect("overload fallback delivered");
        assert_eq!(incoming.content, "before  after");
        assert!(incoming.attachments.is_empty());
        assert!(!incoming.content.contains(&fragment));
        assert_eq!(
            jobs_rx
                .recv()
                .await
                .expect("queued job remains first")
                .target_jid,
            "first@example.com"
        );
    }

    #[tokio::test]
    async fn excess_attachment_urls_fail_closed_without_downloads() {
        let body = (0..=MAX_OOB_ATTACHMENTS)
            .map(|index| {
                let fragment = hex::encode([index as u8; 44]);
                format!("aesgcm://files.invalid/{index}.bin#{fragment}")
            })
            .collect::<Vec<_>>()
            .join(" ");
        let job = InboundAttachmentJob {
            payloads: Vec::new(),
            incoming: IncomingMessage::new("xmpp", "sender@example.com", body),
            target_jid: "sender@example.com".to_string(),
        };
        let (tx, mut rx) = mpsc::channel(1);
        let reply_targets = Arc::new(RwLock::new(LruCache::new(
            NonZeroUsize::new(1).expect("non-zero cache size"),
        )));

        deliver_inbound_job_without_downloads(job, &tx, &reply_targets).await;

        let incoming = rx.recv().await.expect("fail-closed message delivered");
        assert!(incoming.content.is_empty());
        assert!(incoming.attachments.is_empty());
    }

    /// Regression for the credential-leak finding: when an `aesgcm://`
    /// download fails, the key-bearing URL must still be recognized (so the
    /// caller strips it from content) while no attachment is produced.
    #[tokio::test]
    async fn failed_aesgcm_download_still_recognized_for_stripping() {
        let fragment = hex::encode([9u8; 44]);
        // Port 1 refuses fast regardless of DNS/egress policy, so the
        // download fails deterministically without network access.
        let url = format!("aesgcm://127.0.0.1:1/x/file.bin#{fragment}");
        let content = format!("here you go {url} enjoy");
        let extraction = extract_inbound_attachments(&[], &content).await;

        assert!(extraction.attachments.is_empty());
        assert_eq!(extraction.recognized_urls, vec![url.clone()]);

        let stripped = strip_attachment_urls(content, &extraction.recognized_urls);
        assert!(!stripped.contains(&url));
        assert!(!stripped.contains(&fragment));
        assert_eq!(stripped, "here you go  enjoy");
    }

    #[test]
    fn public_attachment_ip_classification() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        let rejected = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), // cloud metadata
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),      // CGNAT
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V4(Ipv4Addr::BROADCAST),
            IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            "fe80::1".parse().unwrap(),
            "fc00::1".parse().unwrap(),
            "ff02::1".parse().unwrap(),
            "::ffff:127.0.0.1".parse().unwrap(),
            "::ffff:10.1.2.3".parse().unwrap(),
        ];
        for ip in rejected {
            assert!(!is_public_attachment_ip(ip), "{ip} must be rejected");
        }
        let accepted = [
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            "2606:4700:4700::1111".parse().unwrap(),
        ];
        for ip in accepted {
            assert!(is_public_attachment_ip(ip), "{ip} must be accepted");
        }
    }

    #[tokio::test]
    async fn download_policy_rejects_unsafe_destinations() {
        // Plain http requires the local-dev opt-in.
        assert!(
            policy_checked_download_client("https://8.8.8.8/file.bin", false)
                .await
                .is_ok()
        );
        assert!(
            policy_checked_download_client("http://8.8.8.8/file.bin", false)
                .await
                .is_err()
        );
        assert!(
            policy_checked_download_client("http://8.8.8.8/file.bin", true)
                .await
                .is_ok()
        );

        // Non-http(s) schemes and embedded credentials are always rejected.
        for bad in [
            "ftp://8.8.8.8/file.bin",
            "file:///etc/passwd",
            "https://user:pass@8.8.8.8/file.bin",
            "https://user@8.8.8.8/file.bin",
        ] {
            assert!(
                policy_checked_download_client(bad, true).await.is_err(),
                "{bad} must be rejected"
            );
        }

        // Loopback / private / link-local destinations are rejected without
        // the opt-in (literal IPs need no DNS) and allowed with it.
        for internal in [
            "https://127.0.0.1:8443/file.bin",
            "https://10.0.0.5/file.bin",
            "https://192.168.0.1/file.bin",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/file.bin",
        ] {
            assert!(
                policy_checked_download_client(internal, false)
                    .await
                    .is_err(),
                "{internal} must be rejected"
            );
        }
        assert!(
            policy_checked_download_client("http://127.0.0.1:8088/file.bin", true)
                .await
                .is_ok()
        );
    }

    #[test]
    fn aesgcm_url_parse_then_decrypt_roundtrip() {
        use aes_gcm::aead::Aead;
        use aes_gcm::aead::generic_array::GenericArray;
        use aes_gcm::{Aes256Gcm, KeyInit};

        let key = [9u8; 32];
        let iv = [1u8; 12];
        let plaintext = b"file bytes over the wire";
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let ciphertext = cipher
            .encrypt(GenericArray::from_slice(&iv), plaintext.as_ref())
            .unwrap();

        let fragment = format!("{}{}", hex::encode(iv), hex::encode(key));
        let url = format!("aesgcm://up.example.com/x/file.bin#{fragment}");
        let (https, iv_p, key_p) = parse_aesgcm_url(&url).unwrap();
        assert_eq!(https, "https://up.example.com/x/file.bin");
        assert_eq!(
            decrypt_aesgcm(&ciphertext, &iv_p, &key_p).unwrap(),
            plaintext
        );
    }

    #[test]
    fn filename_from_url_handles_extension_query_and_opaque_segments() {
        assert_eq!(
            filename_from_url("https://up.example.com/abc/photo.png").as_deref(),
            Some("photo.png")
        );
        // Query and fragment are stripped.
        assert_eq!(
            filename_from_url("https://up.example.com/x/doc.pdf?token=1#frag").as_deref(),
            Some("doc.pdf")
        );
        // Opaque, extensionless segment is kept (was previously dropped to None,
        // which collapsed to a shared "file" downstream).
        assert_eq!(
            filename_from_url("https://up.example.com/9f2c1a7b").as_deref(),
            Some("9f2c1a7b")
        );
        // Distinct opaque URLs yield distinct names (no collision).
        assert_ne!(
            filename_from_url("https://up/aaaa"),
            filename_from_url("https://up/bbbb")
        );
        // Trailing slash / empty final segment → None.
        assert_eq!(filename_from_url("https://up.example.com/"), None);
    }

    #[test]
    fn omemo_publish_options_use_open_access_model() {
        let options = omemo_publish_options();
        let form = options.form.expect("publish options form");
        assert_eq!(
            form.form_type(),
            Some("http://jabber.org/protocol/pubsub#publish-options")
        );

        let access_model = form
            .fields
            .iter()
            .find(|field| field.var.as_deref() == Some("pubsub#access_model"))
            .expect("access model field");
        assert_eq!(access_model.type_, FieldType::ListSingle);
        assert_eq!(access_model.values, vec!["open".to_string()]);
    }

    #[test]
    fn latest_pubsub_items_request_limits_to_latest_item() {
        let items = latest_pubsub_items_request(ns::LEGACY_OMEMO_DEVICELIST);
        assert_eq!(items.max_items, Some(1));
        assert_eq!(items.node.0, ns::LEGACY_OMEMO_DEVICELIST);
    }

    #[test]
    fn latest_pubsub_payload_prefers_last_payload() {
        let first = "<first xmlns='urn:test'/>".parse::<Element>().unwrap();
        let second = "<second xmlns='urn:test'/>".parse::<Element>().unwrap();
        let items = Items {
            max_items: None,
            node: NodeName("urn:test:node".to_string()),
            subid: None,
            items: vec![
                PubSubItem {
                    id: None,
                    publisher: None,
                    payload: Some(first),
                },
                PubSubItem {
                    id: None,
                    publisher: None,
                    payload: Some(second.clone()),
                },
            ],
        };

        let payload = latest_pubsub_payload(items).expect("payload");
        assert_eq!(payload, second);
    }

    #[test]
    fn parse_muc_affiliation_jids_extracts_unique_bare_jids() {
        let payload = format!(
            "<query xmlns='{MUC_ADMIN_NS}'>\
                <item affiliation='member' jid='alice@example.com/laptop'/>\
                <item affiliation='member' jid='alice@example.com/phone'/>\
                <item affiliation='admin' jid='bob@example.com'/>\
            </query>"
        )
        .parse::<Element>()
        .expect("valid affiliation response");

        let jids = parse_muc_affiliation_jids(payload).expect("parsed affiliation jids");
        assert_eq!(jids, vec!["alice@example.com", "bob@example.com"]);
    }

    #[test]
    fn xmpp_sender_device_id_is_parsed_from_metadata() {
        let metadata = serde_json::json!({
            "xmpp_sender_device_id": 12345_u32,
        });

        assert_eq!(xmpp_sender_device_id_from_metadata(&metadata), Some(12345));
    }

    #[test]
    fn iq_error_is_retryable_for_publish_options() {
        let err = ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: "XMPP IQ returned error: conflict".into(),
        };
        assert!(is_xmpp_iq_error(&err));
    }

    #[test]
    fn timeout_is_not_retryable_as_publish_options_error() {
        let err = ChannelError::SendFailed {
            name: "xmpp".into(),
            reason: "timed out waiting for XMPP IQ response".into(),
        };
        assert!(!is_xmpp_iq_error(&err));
    }

    fn test_config() -> XmppConfig {
        let omemo_store_dir =
            std::env::temp_dir().join(format!("lunarwing-xmpp-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&omemo_store_dir).expect("create test omemo dir");
        XmppConfig {
            jid: "bot@example.com".to_string(),
            password: SecretString::from("password".to_string()),
            allow_from: vec!["alice@example.com".to_string()],
            dm_policy: "allowlist".to_string(),
            allow_rooms: vec!["room@conference.example.com".to_string()],
            encrypted_rooms: vec![],
            device_id: 0,
            omemo_store_dir,
            allow_plaintext_fallback: true,
            max_messages_per_hour: 0,
            max_delayed_message_age_secs: 3600,
            muc_history_max_stanzas: 0,
        }
    }

    async fn recv_outbound(channel: &XmppChannel) -> OutboundMessage {
        let mut guard = channel.outbound_rx.lock().await;
        let rx = guard.as_mut().expect("receiver available");
        rx.recv().await.expect("outbound message available")
    }

    fn temp_pairing_store() -> (TempDir, PairingStore) {
        let dir = TempDir::new().expect("tempdir");
        let store = PairingStore::with_base_dir(dir.path().to_path_buf());
        (dir, store)
    }

    fn simulate_bound_session(channel: &XmppChannel) {
        channel
            .connected
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn clear_bound_session(channel: &XmppChannel) {
        channel
            .connected
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// WI#270: proactive enqueue must be refused while no session is bound,
    /// instead of accepting into the memory-only outbound queue where a
    /// restart would silently drop the "acked" stanza.
    #[tokio::test]
    async fn queue_outbound_refused_without_bound_session() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");

        let err = channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "proactive".to_string(),
                false,
                None,
            )
            .await
            .expect_err("enqueue without a bound session must fail");

        match err {
            ChannelError::SendFailed { name, reason } => {
                assert_eq!(name, "xmpp");
                assert!(reason.contains("not connected"), "got: {reason}");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let mut guard = channel.outbound_rx.lock().await;
        let rx = guard.as_mut().expect("receiver available");
        assert!(rx.try_recv().is_err(), "refused message must not be queued");

        // Once a session is bound, enqueue succeeds again.
        drop(guard);
        simulate_bound_session(&channel);
        channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "proactive".to_string(),
                false,
                None,
            )
            .await
            .expect("enqueue succeeds with a bound session");
        let outbound = recv_outbound(&channel).await;
        assert_eq!(outbound.body, "proactive");
    }

    /// WI#270: after a disconnect, a shutdown must not re-enable enqueue —
    /// the gate tracks the live connection flag, not channel lifetime.
    #[tokio::test]
    async fn broadcast_refused_after_shutdown_disconnect() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        simulate_bound_session(&channel);
        clear_bound_session(&channel);

        let err = channel
            .broadcast(
                "alice@example.com",
                OutgoingResponse::text("post-disconnect"),
            )
            .await
            .expect_err("broadcast after disconnect must fail");
        assert!(err.to_string().contains("not connected"), "got: {err}");
    }

    #[test]
    fn outbound_pending_slot_decrements_counter_on_drop() {
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        {
            let _slot = OutboundPendingSlot(Arc::clone(&counter));
            assert_eq!(
                counter.load(std::sync::atomic::Ordering::Acquire),
                1,
                "slot must not decrement while the message is owned"
            );
        }
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::Acquire),
            0,
            "slot must decrement when the client task is done with the message"
        );
    }

    /// WI#270: shutdown with an unowned queued message (client task never
    /// consumed it) must warn instead of silently dropping, and must not
    /// hang past the bounded drain window.
    #[tokio::test]
    async fn shutdown_reports_undrained_outbound_queue() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        simulate_bound_session(&channel);

        channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "never processed".to_string(),
                false,
                None,
            )
            .await
            .expect("enqueue succeeds with a bound session");
        assert_eq!(
            channel
                .outbound_pending
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );

        // No client task is running (start() was never called), so the
        // message cannot be drained: shutdown must complete within the
        // bounded window while the message stays pending.
        let started = Instant::now();
        channel.shutdown().await.expect("shutdown succeeds");
        assert!(
            started.elapsed() >= OUTBOUND_SHUTDOWN_DRAIN_TIMEOUT,
            "shutdown must wait the full drain window before giving up"
        );
        assert_eq!(
            channel
                .outbound_pending
                .load(std::sync::atomic::Ordering::Acquire),
            1,
            "undrained message must still be counted"
        );

        // A drained queue must not stall shutdown.
        channel
            .outbound_pending
            .store(0, std::sync::atomic::Ordering::Release);
        let started = Instant::now();
        channel.shutdown().await.expect("second shutdown succeeds");
        assert!(
            started.elapsed() < OUTBOUND_SHUTDOWN_DRAIN_TIMEOUT,
            "empty queue must not wait the drain window"
        );
    }

    /// WI#270: shutdown must return as soon as the client task finishes
    /// processing the queued message, not wait out the full window.
    #[tokio::test]
    async fn shutdown_drain_waits_for_client_task_to_consume() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        simulate_bound_session(&channel);

        channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "drain me".to_string(),
                false,
                None,
            )
            .await
            .expect("enqueue succeeds with a bound session");

        // Simulate the client task taking ownership of the queued message
        // shortly after shutdown begins: the drain loop must observe the
        // counter drop and finish early.
        let pending = Arc::clone(&channel.outbound_pending);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            pending.store(0, std::sync::atomic::Ordering::Release);
        });

        let started = Instant::now();
        channel.shutdown().await.expect("shutdown succeeds");
        assert!(
            started.elapsed() < OUTBOUND_SHUTDOWN_DRAIN_TIMEOUT,
            "drain must finish once the queue is consumed"
        );
    }

    /// WI#277: every acked outbound message is persisted to the durable
    /// spool BEFORE the enqueue returns, and the queued copy carries the
    /// spool key so the client task can resolve the record after sending.
    #[tokio::test]
    async fn queue_outbound_persists_to_spool_before_ack() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        simulate_bound_session(&channel);

        channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "durable".to_string(),
                false,
                None,
            )
            .await
            .expect("enqueue succeeds with a bound session");

        let spool_dir = channel.config.omemo_store_dir.join("spool");
        let entries: Vec<_> = fs::read_dir(&spool_dir)
            .expect("spool dir exists")
            .collect::<Result<_, _>>()
            .expect("spool dir readable");
        assert_eq!(
            entries.len(),
            1,
            "exactly one spool record before any send happens"
        );

        let outbound = recv_outbound(&channel).await;
        assert_eq!(outbound.body, "durable");
        let key = outbound
            .spool_key
            .as_deref()
            .expect("spooled message carries its record key");
        let record = fs::read_to_string(spool_dir.join(format!("{key}.json")))
            .expect("spool record readable");
        assert!(record.contains("durable"));
        assert!(record.contains("alice@example.com"));
    }

    /// WI#277 restart window: a message acked by one channel instance is
    /// replayed from the spool by the NEXT instance sharing the same data
    /// directory — the daemon/bridge restart case from WI#270 PR Digest #59.
    #[tokio::test]
    async fn spooled_message_survives_channel_restart() {
        let config = test_config();
        let spool_dir = config.omemo_store_dir.join("spool");
        {
            let first = XmppChannel::new(config.clone())
                .await
                .expect("first channel initializes");
            simulate_bound_session(&first);
            first
                .queue_outbound(
                    "alice@example.com".to_string(),
                    "before restart".to_string(),
                    false,
                    None,
                )
                .await
                .expect("first enqueue succeeds");
            first
                .queue_outbound(
                    "room@conference.example.com".to_string(),
                    "also before restart".to_string(),
                    true,
                    None,
                )
                .await
                .expect("second enqueue succeeds");
            // The process "exits" here without start(): the memory-only
            // queue dies with the instance.
        }

        let second = XmppChannel::new(config)
            .await
            .expect("second channel initializes");
        let keys = second.spool.list_pending().expect("list pending");
        assert_eq!(
            keys.len(),
            2,
            "both acked messages survive the restart in the spool"
        );

        // Replay: claim, send, complete — oldest first.
        let first_claim = second
            .spool
            .claim(&keys[0])
            .expect("claim first")
            .expect("first record present");
        let msg = first_claim.message();
        assert_eq!(msg.body, "before restart");
        assert!(!msg.groupchat);
        second
            .spool
            .complete(&first_claim.key)
            .expect("complete first");
        let second_claim = second
            .spool
            .claim(&keys[1])
            .expect("claim second")
            .expect("second record present");
        assert_eq!(second_claim.message().body, "also before restart");
        assert!(second_claim.message().groupchat);
        second
            .spool
            .complete(&second_claim.key)
            .expect("complete second");
        assert_eq!(second.spool.pending_count(), 0);
        assert!(
            fs::read_dir(&spool_dir)
                .expect("spool dir readable")
                .next()
                .is_none(),
            "spool dir must be empty once every record is sent"
        );
    }

    /// WI#277: when the client task is gone, the enqueue fails AND the
    /// just-persisted spool record is discarded — the caller was never
    /// acked, so a replay must not resurrect the message after a restart.
    #[tokio::test]
    async fn failed_enqueue_discards_spool_record() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        simulate_bound_session(&channel);
        // Simulate a dead client task: take and drop the receiver.
        let rx = channel.outbound_rx.lock().await.take();
        drop(rx);

        let err = channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "lost task".to_string(),
                false,
                None,
            )
            .await
            .expect_err("enqueue must fail when the client task is gone");
        assert!(
            err.to_string().contains("outbound channel closed"),
            "got: {err}"
        );
        assert_eq!(
            channel.spool.pending_count(),
            0,
            "no ack was issued, so nothing may remain spooled"
        );
    }

    /// WI#277: a channel that cannot persist outbound messages must fail to
    /// start rather than ack sends it might lose across a restart.
    #[tokio::test]
    async fn channel_startup_fails_when_spool_dir_unusable() {
        let config = test_config();
        // A regular file where the spool directory must be created.
        fs::write(config.omemo_store_dir.join("spool"), b"occupied").expect("write blocker file");
        let err = match XmppChannel::new(config).await {
            Ok(_) => panic!("startup must fail when the spool directory cannot be created"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("spool"),
            "error must name the spool, got: {err}"
        );
    }

    #[tokio::test]
    async fn health_check_reflects_connection_state() {
        // Goal-26 stress finding F3: native XMPP health was unconditional
        // `Ok(())`, so a channel failing to reach its bridge still reported
        // healthy. Health must track the bound-session state.
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");

        let result = channel.health_check().await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("no bound XMPP session"),
            "expected disconnected health error, got: {err}"
        );

        channel
            .connected
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(channel.health_check().await.is_ok());

        channel.shutdown().await.expect("shutdown succeeds");
        assert!(channel.health_check().await.is_err());
    }

    #[test]
    fn connection_guard_clears_stale_connected_state_on_task_exit() {
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let _guard = XmppConnectionGuard(Arc::clone(&connected));
            assert!(connected.load(std::sync::atomic::Ordering::Acquire));
        }
        assert!(!connected.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn respond_uses_explicit_xmpp_target_metadata() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        simulate_bound_session(&channel);
        let msg = IncomingMessage::new("xmpp", "room@conference.example.com", "hi").with_metadata(
            serde_json::json!({
                "chat_type": "group",
                "xmpp_target": "room@conference.example.com",
                "xmpp_room": "room@conference.example.com",
                "xmpp_type": "groupchat",
            }),
        );

        channel
            .respond(&msg, OutgoingResponse::text("reply"))
            .await
            .expect("respond queues outbound message");

        let outbound = recv_outbound(&channel).await;
        assert_eq!(outbound.to, "room@conference.example.com");
        assert!(outbound.groupchat);
        assert_eq!(outbound.body, "reply");
        assert_eq!(outbound.preferred_device_id, None);
    }

    #[tokio::test]
    async fn respond_carries_sender_device_preference_for_direct_omemo_reply() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        simulate_bound_session(&channel);
        let msg = IncomingMessage::new("xmpp", "alice@example.com", "hi").with_metadata(
            serde_json::json!({
                "chat_type": "private",
                "xmpp_from": "alice@example.com",
                "xmpp_target": "alice@example.com",
                "xmpp_type": "chat",
                "xmpp_sender_device_id": 4242_u32,
            }),
        );

        channel
            .respond(&msg, OutgoingResponse::text("reply"))
            .await
            .expect("respond queues outbound message");

        let outbound = recv_outbound(&channel).await;
        assert_eq!(outbound.to, "alice@example.com");
        assert!(!outbound.groupchat);
        assert_eq!(outbound.preferred_device_id, Some(4242));
    }

    #[tokio::test]
    async fn broadcast_uses_known_room_targets_as_groupchat() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        simulate_bound_session(&channel);
        channel
            .muc_participants
            .write()
            .await
            .insert("room@conference.example.com".to_string(), HashSet::new());

        channel
            .broadcast(
                "room@conference.example.com",
                OutgoingResponse::text("proactive room message"),
            )
            .await
            .expect("broadcast queues outbound message");

        let outbound = recv_outbound(&channel).await;
        assert_eq!(outbound.to, "room@conference.example.com");
        assert!(outbound.groupchat);
    }

    #[tokio::test]
    async fn broadcast_with_attachments_enqueues_attachment() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        simulate_bound_session(&channel);

        let metadata = serde_json::json!({ "xmpp_target": "alice@example.com" });
        channel
            .broadcast_with_attachments(
                "alice@example.com",
                "here is a file".to_string(),
                &metadata,
                vec![OutboundAttachment {
                    filename: "photo.png".to_string(),
                    mime_type: "image/png".to_string(),
                    data: vec![1, 2, 3, 4],
                }],
            )
            .await
            .expect("broadcast_with_attachments queues outbound message");

        let outbound = recv_outbound(&channel).await;
        assert_eq!(outbound.to, "alice@example.com");
        assert!(!outbound.groupchat);
        assert_eq!(outbound.body, "here is a file");
        assert_eq!(outbound.attachments.len(), 1);
        assert_eq!(outbound.attachments[0].filename, "photo.png");
        assert_eq!(outbound.attachments[0].mime_type, "image/png");
        assert_eq!(outbound.attachments[0].data, vec![1, 2, 3, 4]);
    }

    #[test]
    fn stanza_is_encrypted_detects_payload() {
        let to: xmpp_parsers::jid::Jid = "alice@example.com".parse().expect("jid parses");

        // A plaintext chat message carries no <encrypted> payload.
        let plaintext = xmpp_parsers::message::Message::chat(to.clone())
            .with_body(xmpp_parsers::message::Lang::from(""), "hello".to_string());
        assert!(!stanza_is_encrypted(&plaintext));

        // A message carrying an <encrypted> element is treated as encrypted, so
        // the OOB URL must not be added in cleartext.
        let mut encrypted = xmpp_parsers::message::Message::chat(to);
        encrypted.payloads.push(
            "<encrypted xmlns='eu.siacs.conversations.axolotl'/>"
                .parse::<Element>()
                .expect("encrypted element parses"),
        );
        assert!(stanza_is_encrypted(&encrypted));
    }

    #[tokio::test]
    async fn queue_outbound_enforces_hourly_message_limit() {
        let mut config = test_config();
        config.max_messages_per_hour = 1;
        let channel = XmppChannel::new(config).await.expect("channel initializes");
        simulate_bound_session(&channel);

        channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "first".to_string(),
                false,
                None,
            )
            .await
            .expect("first outbound message should queue");

        let err = channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "second".to_string(),
                false,
                None,
            )
            .await
            .expect_err("second outbound message should hit the rate limit");

        match err {
            ChannelError::SendFailed { name, reason } => {
                assert_eq!(name, "xmpp");
                assert!(reason.contains("1 messages/hour"));
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let outbound = recv_outbound(&channel).await;
        assert_eq!(outbound.body, "first");

        let mut guard = channel.outbound_rx.lock().await;
        let rx = guard.as_mut().expect("receiver available");
        assert!(
            rx.try_recv().is_err(),
            "rate-limited message should not queue"
        );
    }

    #[tokio::test]
    async fn live_outbound_rate_limit_override_can_disable_and_reset_counter() {
        let mut config = test_config();
        config.max_messages_per_hour = 1;
        let channel = XmppChannel::new(config).await.expect("channel initializes");
        simulate_bound_session(&channel);

        channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "first".to_string(),
                false,
                None,
            )
            .await
            .expect("first outbound message should queue");
        assert_eq!(
            channel.outbound_rate_limit_diagnostics().await,
            OutboundRateLimitDiagnostics {
                max_messages_per_hour: 1,
                messages_in_current_window: 1,
            }
        );

        assert!(
            channel
                .queue_outbound(
                    "alice@example.com".to_string(),
                    "second".to_string(),
                    false,
                    None,
                )
                .await
                .is_err(),
            "second message should be blocked before override"
        );

        let disabled = channel.set_outbound_rate_limit(0, false).await;
        assert_eq!(
            disabled,
            OutboundRateLimitDiagnostics {
                max_messages_per_hour: 0,
                messages_in_current_window: 1,
            }
        );

        channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "third".to_string(),
                false,
                None,
            )
            .await
            .expect("override should allow outbound message");

        let reset = channel.set_outbound_rate_limit(2, true).await;
        assert_eq!(
            reset,
            OutboundRateLimitDiagnostics {
                max_messages_per_hour: 2,
                messages_in_current_window: 0,
            }
        );

        channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "fourth".to_string(),
                false,
                None,
            )
            .await
            .expect("first post-reset message should queue");
        channel
            .queue_outbound(
                "alice@example.com".to_string(),
                "fifth".to_string(),
                false,
                None,
            )
            .await
            .expect("second post-reset message should queue");
        assert!(
            channel
                .queue_outbound(
                    "alice@example.com".to_string(),
                    "sixth".to_string(),
                    false,
                    None,
                )
                .await
                .is_err(),
            "third post-reset message should hit the new limit"
        );
    }

    #[tokio::test]
    async fn muc_encryption_diagnostics_reports_ready_room_counts() {
        let mut config = test_config();
        config.encrypted_rooms = vec!["room@conference.example.com".to_string()];

        let channel = XmppChannel::new(config).await.expect("channel initializes");
        channel.encrypted_room_states.write().await.insert(
            "room@conference.example.com".to_string(),
            EncryptedRoomState {
                ready: true,
                last_error: Some("last room error".to_string()),
                ..EncryptedRoomState::default()
            },
        );

        let diagnostics = channel.muc_encryption_diagnostics().await;
        assert_eq!(diagnostics.encrypted_rooms_total, 1);
        assert_eq!(diagnostics.encrypted_rooms_ready, 1);
        assert_eq!(
            diagnostics.last_room_error.as_deref(),
            Some("last room error")
        );
    }

    #[tokio::test]
    async fn muc_presence_diagnostics_reports_only_rooms_with_presence() {
        let channel = XmppChannel::new(test_config())
            .await
            .expect("channel initializes");
        channel.muc_participants.write().await.insert(
            "room@conference.example.com".to_string(),
            HashSet::from([String::from("lunarwing")]),
        );
        channel
            .muc_participants
            .write()
            .await
            .insert("empty@conference.example.com".to_string(), HashSet::new());

        let diagnostics = channel.muc_presence_diagnostics().await;
        assert_eq!(
            diagnostics.rooms_with_presence,
            vec!["room@conference.example.com"]
        );
    }

    #[tokio::test]
    async fn handle_presence_stanza_tracks_real_jids_for_encrypted_rooms() {
        let mut config = test_config();
        config.encrypted_rooms = vec!["room@conference.example.com".to_string()];
        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");

        let presence = Presence::try_from(
            "<presence xmlns='jabber:client' from='room@conference.example.com/alice'>\
                <x xmlns='http://jabber.org/protocol/muc#user'>\
                    <item affiliation='member' jid='alice@example.com/laptop' role='participant'/>\
                </x>\
            </presence>"
                .parse::<Element>()
                .expect("valid presence xml"),
        )
        .expect("valid presence");

        handle_presence_stanza(
            presence,
            &config,
            &channel.muc_participants,
            &channel.encrypted_room_states,
        )
        .await;

        let states = channel.encrypted_room_states.read().await;
        let state = states
            .get("room@conference.example.com")
            .expect("encrypted room state");
        assert_eq!(
            state.occupant_real_jids.get("alice").map(String::as_str),
            Some("alice@example.com")
        );
        assert!(state.members.contains("alice@example.com"));
    }

    #[tokio::test]
    async fn handle_presence_stanza_tracks_self_nick_for_plain_rooms() {
        let config = test_config();
        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let presence = xmpp_parsers::presence::Presence::try_from(
            "<presence xmlns='jabber:client' from='room@conference.example.com/ruffles'>\
                <x xmlns='http://jabber.org/protocol/muc#user'>\
                    <item affiliation='none' role='participant' nick='ruffles'/>\
                    <status code='110'/>\
                </x>\
            </presence>"
                .parse::<Element>()
                .expect("valid presence xml"),
        )
        .expect("valid presence");

        handle_presence_stanza(
            presence,
            &config,
            &channel.muc_participants,
            &channel.encrypted_room_states,
        )
        .await;

        let states = channel.encrypted_room_states.read().await;
        assert_eq!(
            states
                .get("room@conference.example.com")
                .and_then(|state| state.self_nick.as_deref()),
            Some("ruffles")
        );
    }

    #[tokio::test]
    async fn old_delayed_delivery_is_not_emitted_as_a_new_message() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        let mut config = test_config();
        config.max_delayed_message_age_secs = 60;
        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();
        let mut msg = xmpp_parsers::message::Message::chat(
            "bot@example.com".parse::<Jid>().expect("valid bot jid"),
        )
        .with_body(Lang::from(""), "replayed instruction".to_string());
        msg.from = Some(
            "alice@example.com/laptop"
                .parse::<Jid>()
                .expect("valid sender"),
        );
        msg.payloads.push(
            "<delay xmlns='urn:xmpp:delay' stamp='2002-09-10T23:08:25Z'/>"
                .parse::<Element>()
                .expect("valid delay payload"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("delayed message handled");

        assert!(
            rx.try_recv().is_err(),
            "old delayed message must be dropped"
        );
    }

    #[tokio::test]
    async fn handle_groupchat_message_sets_explicit_target_and_group_metadata() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        let config = test_config();
        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        let mut msg = xmpp_parsers::message::Message::groupchat(
            "room@conference.example.com"
                .parse::<Jid>()
                .expect("valid room jid"),
        )
        .with_body(Lang::from(""), "hello room".to_string());
        msg.from = Some(
            "room@conference.example.com/alice"
                .parse::<Jid>()
                .expect("valid occupant jid"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        let incoming = rx.recv().await.expect("incoming message emitted");
        assert_eq!(incoming.user_id, "room@conference.example.com");
        assert_eq!(incoming.owner_id, "bot@example.com");
        assert_eq!(incoming.sender_id, "room@conference.example.com/alice");
        assert_eq!(incoming.user_name.as_deref(), Some("alice"));
        assert_eq!(
            incoming
                .metadata
                .get("chat_type")
                .and_then(|value| value.as_str()),
            Some("group")
        );
        assert_eq!(
            incoming
                .metadata
                .get("xmpp_target")
                .and_then(|value| value.as_str()),
            Some("room@conference.example.com")
        );
        assert_eq!(
            incoming
                .metadata
                .get("xmpp_nick")
                .and_then(|value| value.as_str()),
            Some("alice")
        );
    }

    #[tokio::test]
    async fn handle_plain_groupchat_from_self_nick_is_dropped() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        let config = test_config();
        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        channel.encrypted_room_states.write().await.insert(
            "room@conference.example.com".to_string(),
            EncryptedRoomState {
                self_nick: Some("ruffles".to_string()),
                ..EncryptedRoomState::default()
            },
        );
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        let mut msg = xmpp_parsers::message::Message::groupchat(
            "room@conference.example.com"
                .parse::<Jid>()
                .expect("valid room jid"),
        )
        .with_body(Lang::from(""), "hello from self".to_string());
        msg.from = Some(
            "room@conference.example.com/ruffles"
                .parse::<Jid>()
                .expect("valid occupant jid"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(
            rx.try_recv().is_err(),
            "self-authored room message should drop"
        );
    }

    #[tokio::test]
    async fn handle_plain_groupchat_in_encrypted_room_is_dropped() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        let mut config = test_config();
        config.encrypted_rooms = vec!["room@conference.example.com".to_string()];

        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        let mut msg = xmpp_parsers::message::Message::groupchat(
            "room@conference.example.com"
                .parse::<Jid>()
                .expect("valid room jid"),
        )
        .with_body(Lang::from(""), "plaintext room message".to_string());
        msg.from = Some(
            "room@conference.example.com/alice"
                .parse::<Jid>()
                .expect("valid occupant jid"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(
            rx.try_recv().is_err(),
            "encrypted room should drop plaintext"
        );
        let diagnostics = channel.omemo.diagnostics().await;
        assert!(
            diagnostics
                .last_omemo_error
                .as_deref()
                .is_some_and(|value| value.contains("arrived without an OMEMO payload"))
        );
    }

    #[tokio::test]
    async fn handle_direct_message_pairing_blocks_delivery_and_replies_with_code() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        let mut config = test_config();
        config.allow_from.clear();
        config.dm_policy = "pairing".to_string();

        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        let mut msg = xmpp_parsers::message::Message::chat(
            "bot@example.com".parse::<Jid>().expect("valid bot jid"),
        )
        .with_body(Lang::from(""), "hello bot".to_string());
        msg.from = Some(
            "eve@example.com/phone"
                .parse::<Jid>()
                .expect("valid sender jid"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(rx.try_recv().is_err(), "pairing-gated DM should be blocked");

        let pending = pairing_store
            .list_pending("xmpp")
            .expect("pending requests");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "eve@example.com");

        let outbound = recv_outbound(&channel).await;
        assert_eq!(outbound.to, "eve@example.com");
        assert!(!outbound.groupchat);
        assert!(outbound.body.contains("lunarwing pairing approve xmpp"));
    }

    /// Deliver one pairing-gated DM from `eve@example.com` through the real
    /// stanza handler.
    async fn deliver_pairing_dm(
        channel: &XmppChannel,
        config: &XmppConfig,
        tx: &mpsc::Sender<IncomingMessage>,
        pairing_store: &PairingStore,
    ) -> Result<(), ChannelError> {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        let mut msg = xmpp_parsers::message::Message::chat(
            "bot@example.com".parse::<Jid>().expect("valid bot jid"),
        )
        .with_body(Lang::from(""), "hello bot".to_string());
        msg.from = Some(
            "eve@example.com/phone"
                .parse::<Jid>()
                .expect("valid sender jid"),
        );
        handle_message_stanza(
            msg,
            tx,
            config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            pairing_store,
            &channel.outbound_tx,
        )
        .await
    }

    /// One pairing-gated DM, the pending code it produced and the capture.
    struct PairingRun {
        first_reply: OutboundMessage,
        code: String,
        capture: DiagnosticCapture,
    }

    /// Run a first and a repeat pairing DM under a live capture.
    async fn run_pairing_dms(channel: &XmppChannel, config: &XmppConfig) -> PairingRun {
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();
        let capture = DiagnosticCapture::new();
        let guard = capture.install();

        deliver_pairing_dm(channel, config, &tx, &pairing_store)
            .await
            .expect("first request");
        let first_reply = recv_outbound(channel).await;
        // The store returns the same code with created=false, so no second
        // reply is queued.
        deliver_pairing_dm(channel, config, &tx, &pairing_store)
            .await
            .expect("repeat request");
        let repeat_reply = channel
            .outbound_rx
            .lock()
            .await
            .as_mut()
            .and_then(|rx| rx.try_recv().ok());
        capture.emit_scrubber_control();
        drop(guard);

        assert!(rx.try_recv().is_err(), "pairing-gated DM should be blocked");
        let pending = pairing_store
            .list_pending("xmpp")
            .expect("pending requests");
        assert_eq!(pending.len(), 1, "repeat request must not add a record");
        let code = pending[0].code.clone();
        assert_eq!(code.len(), 8, "ordinary pairing codes are eight bytes");
        assert!(
            repeat_reply.is_none(),
            "repeat request must not resend instructions"
        );

        PairingRun {
            first_reply,
            code,
            capture,
        }
    }

    /// Assert every sink carried both lifecycle records, kept the sender and
    /// the created transition, and never carried the code. Messages are
    /// value-free: a failure must not print the code.
    fn assert_pairing_diagnostics(run: &mut PairingRun, marker: &str, sender: &str) {
        for (sink, text) in run.capture.sink_texts() {
            pairing_diagnostics::assert_count(sink, &text, marker, 2, "pairing lifecycle event");
            pairing_diagnostics::assert_present(sink, &text, "created=true", "first-request state");
            pairing_diagnostics::assert_present(
                sink,
                &text,
                "created=false",
                "repeat-request state",
            );
            pairing_diagnostics::assert_present(sink, &text, sender, "sender");
            pairing_diagnostics::assert_absent(sink, &text, &run.code, "pairing code");
        }
        pairing_diagnostics::assert_positive_control(&mut run.capture);
    }

    /// WI#1170: the pairing code reaches the sender through the pairing reply
    /// (the intended flow) and must not reach any diagnostic sink — on the
    /// first request or on a repeat, which re-reads the stored code.
    #[tokio::test]
    async fn pairing_request_keeps_the_code_out_of_every_diagnostic_sink() {
        let mut config = test_config();
        config.allow_from.clear();
        config.dm_policy = "pairing".to_string();
        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");

        let mut run = run_pairing_dms(&channel, &config).await;

        assert!(
            run.first_reply.body.contains(&run.code),
            "first request must send the intended instructions with the code"
        );
        assert_pairing_diagnostics(&mut run, "XMPP pairing request upserted", "eve@example.com");
    }

    /// The authorized side of the flow is untouched: after an operator
    /// approves the pending request the sender is allowed and the record is
    /// gone.
    #[tokio::test]
    async fn pairing_approval_still_authorizes_and_clears_the_request() {
        let mut config = test_config();
        config.allow_from.clear();
        config.dm_policy = "pairing".to_string();
        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, _rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        deliver_pairing_dm(&channel, &config, &tx, &pairing_store)
            .await
            .expect("first request");
        let pending = pairing_store
            .list_pending("xmpp")
            .expect("pending requests");
        assert_eq!(pending.len(), 1);

        pairing_store
            .approve("xmpp", &pending[0].code)
            .expect("operator approves");
        assert!(
            pairing_store
                .list_pending("xmpp")
                .expect("pending requests")
                .is_empty(),
            "an approved request must leave the pending list"
        );
        assert!(
            is_sender_allowed_with_pairing(&config, "eve@example.com", &pairing_store),
            "an approved sender must be authorized"
        );
    }

    /// Build a channel whose OMEMO manager carries an explicit KEX policy.
    ///
    /// `XmppChannel::new` resolves the policy from `LUNARWING_OMEMO_KEX_POLICY`,
    /// which cannot be set per test without racing the others, so the manager is
    /// rebuilt with [`OmemoManager::with_kex_policy`] and swapped in.
    async fn test_channel_with_policy(
        config: &XmppConfig,
        policy: pq::OmemoKexPolicy,
    ) -> XmppChannel {
        let mut channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        channel.omemo = Arc::new(
            OmemoManager::with_kex_policy(config, policy)
                .await
                .expect("OMEMO manager initializes"),
        );
        channel
    }

    /// A legacy-namespace payload whose `<header>` parses but whose `<key>` is
    /// addressed to no device this daemon owns, so `decrypt` fails. `rid` is
    /// `u32::MAX` because the local device id is a random non-zero `u32`.
    fn undecryptable_omemo_payload() -> Element {
        let payload = "<encrypted xmlns='eu.siacs.conversations.axolotl'>\
             <header sid='7'>\
                 <key rid='4294967295'>AAAA</key>\
                 <iv>AAAAAAAAAAAAAAAAAAAAAA==</iv>\
             </header>\
             <payload>AAAA</payload>\
         </encrypted>"
            .parse::<Element>()
            .expect("valid xml");

        // Guard against this fixture silently drifting into the parse-failure
        // branch, which would leave the decrypt-failure site untested.
        assert!(
            Encrypted::try_from(payload.clone()).is_ok(),
            "the decrypt fixture must parse; only decryption may fail"
        );
        payload
    }

    /// A legacy-namespace payload with no `<header>`, so `Encrypted::try_from`
    /// fails and the parse-failure branch runs.
    fn unparseable_omemo_payload() -> Element {
        "<encrypted xmlns='eu.siacs.conversations.axolotl'><broken/></encrypted>"
            .parse::<Element>()
            .expect("valid xml")
    }

    fn inbound_dm(payload: Element, body: &str) -> xmpp_parsers::message::Message {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        let mut msg =
            xmpp_parsers::message::Message::chat(Some("bot@example.com".parse::<Jid>().unwrap()));
        msg.from = Some("alice@example.com/phone".parse::<Jid>().expect("valid jid"));
        msg.bodies.insert(Lang::from(""), body.to_string());
        msg.payloads.push(payload);
        msg
    }

    /// WI#1265: the receive-path sites consulted only `allow_plaintext_fallback`.
    /// Under `hybrid-required` a stanza that claimed OMEMO and failed is a
    /// negotiation this daemon lost, so it must not be delivered from the body
    /// even when the channel would otherwise accept cleartext.
    #[tokio::test]
    async fn hybrid_required_refuses_receive_fallback_after_a_failed_decrypt() {
        let mut config = test_config();
        config.allow_plaintext_fallback = true;
        let channel = test_channel_with_policy(&config, pq::OmemoKexPolicy::HybridRequired).await;
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        handle_message_stanza(
            inbound_dm(
                undecryptable_omemo_payload(),
                "attacker-chosen body must not be delivered",
            ),
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(
            rx.try_recv().is_err(),
            "an undecryptable OMEMO DM must not fall back to plaintext under hybrid-required"
        );
    }

    /// The decrypt-failure refusal must be driven by the policy, not by the
    /// payload: the very same stanza still falls back under `hybrid-first`.
    /// Without this control, a fixture that failed to parse at all would make
    /// the refusal test above pass for the wrong reason.
    #[tokio::test]
    async fn failed_decrypt_still_falls_back_when_the_policy_permits_it() {
        let mut config = test_config();
        config.allow_plaintext_fallback = true;
        let channel = test_channel_with_policy(&config, pq::OmemoKexPolicy::HybridFirst).await;
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        handle_message_stanza(
            inbound_dm(undecryptable_omemo_payload(), "fallback body"),
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        let incoming = rx
            .try_recv()
            .expect("hybrid-first must keep the channel fallback for a failed decrypt");
        assert_eq!(incoming.content, "fallback body");
    }

    /// Same defect, second site: an unparseable `<encrypted>` payload.
    #[tokio::test]
    async fn hybrid_required_refuses_receive_fallback_after_a_parse_failure() {
        let mut config = test_config();
        config.allow_plaintext_fallback = true;
        let channel = test_channel_with_policy(&config, pq::OmemoKexPolicy::HybridRequired).await;
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        handle_message_stanza(
            inbound_dm(
                unparseable_omemo_payload(),
                "attacker-chosen body must not be delivered",
            ),
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(
            rx.try_recv().is_err(),
            "an unparseable OMEMO DM must not fall back to plaintext under hybrid-required"
        );
    }

    /// The gate must not over-refuse: under the default and the `classical-only`
    /// migration hatch, an inbound stanza that never claimed OMEMO keeps being
    /// delivered, and a failed OMEMO negotiation still falls back exactly as
    /// `allow_plaintext_fallback` allows.
    #[tokio::test]
    async fn receive_fallback_still_honours_the_channel_setting_under_permitting_policies() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        for policy in [
            pq::OmemoKexPolicy::HybridFirst,
            pq::OmemoKexPolicy::ClassicalOnly,
        ] {
            let mut config = test_config();
            config.allow_plaintext_fallback = true;
            let channel = test_channel_with_policy(&config, policy).await;
            let (tx, mut rx) = mpsc::channel(4);
            let (_pairing_dir, pairing_store) = temp_pairing_store();

            // Control 1: a failed negotiation still falls back.
            handle_message_stanza(
                inbound_dm(unparseable_omemo_payload(), "fallback body"),
                &tx,
                &config,
                &channel.reply_targets,
                &channel.omemo,
                &channel.muc_participants,
                &channel.encrypted_room_states,
                &pairing_store,
                &channel.outbound_tx,
            )
            .await
            .expect("message handled");

            let incoming = rx.try_recv().unwrap_or_else(|err| {
                panic!("{policy} must keep the channel fallback for a failed negotiation: {err}")
            });
            assert_eq!(incoming.content, "fallback body");

            // Control 2: an ordinary plaintext DM is untouched by the rule.
            let mut plain = xmpp_parsers::message::Message::chat(Some(
                "bot@example.com".parse::<Jid>().unwrap(),
            ));
            plain.from = Some("alice@example.com/phone".parse::<Jid>().expect("valid jid"));
            plain
                .bodies
                .insert(Lang::from(""), "ordinary plaintext".to_string());

            handle_message_stanza(
                plain,
                &tx,
                &config,
                &channel.reply_targets,
                &channel.omemo,
                &channel.muc_participants,
                &channel.encrypted_room_states,
                &pairing_store,
                &channel.outbound_tx,
            )
            .await
            .expect("message handled");

            let incoming = rx.try_recv().unwrap_or_else(|err| {
                panic!("{policy} must keep delivering ordinary plaintext DMs: {err}")
            });
            assert_eq!(incoming.content, "ordinary plaintext");
        }
    }

    #[tokio::test]
    async fn malformed_omemo_payload_records_bridge_diagnostic_error() {
        use xmpp_parsers::jid::Jid;

        let mut config = test_config();
        config.allow_plaintext_fallback = false;

        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        let mut msg =
            xmpp_parsers::message::Message::chat(Some("bot@example.com".parse::<Jid>().unwrap()));
        msg.from = Some("alice@example.com/phone".parse::<Jid>().expect("valid jid"));
        msg.payloads.push(
            "<encrypted xmlns='eu.siacs.conversations.axolotl'><broken/></encrypted>"
                .parse::<Element>()
                .expect("valid xml"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(
            rx.try_recv().is_err(),
            "malformed OMEMO should not emit an incoming message"
        );
        let diagnostics = channel.omemo.diagnostics().await;
        let error = diagnostics
            .last_omemo_error
            .expect("last_omemo_error should be set");
        assert!(error.contains("OMEMO payload parse failed from alice@example.com"));
    }

    #[tokio::test]
    async fn foreign_namespace_omemo_payload_is_refused_and_never_falls_back() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        // Plaintext fallback is deliberately ON: the refusal must hold even
        // when the channel would otherwise accept a cleartext body, because a
        // container in an unknown namespace is not a plaintext message.
        let mut config = test_config();
        config.allow_plaintext_fallback = true;

        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        let mut msg =
            xmpp_parsers::message::Message::chat(Some("bot@example.com".parse::<Jid>().unwrap()));
        msg.from = Some("alice@example.com/phone".parse::<Jid>().expect("valid jid"));
        msg.bodies.insert(
            Lang::from(""),
            "this body must never be delivered".to_string(),
        );
        msg.payloads.push(
            "<encrypted xmlns='urn:monocles:omemo-pq:1'><header sid='7'/></encrypted>"
                .parse::<Element>()
                .expect("valid xml"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(
            rx.try_recv().is_err(),
            "a foreign-namespace encrypted payload must not emit an incoming message"
        );
        let diagnostics = channel.omemo.diagnostics().await;
        let error = diagnostics
            .last_omemo_error
            .expect("last_omemo_error should be set");
        assert!(error.contains("unsupported namespace urn:monocles:omemo-pq:1"));
        assert!(error.contains("alice@example.com"));
    }

    #[tokio::test]
    async fn foreign_namespace_payload_is_refused_even_with_a_legacy_payload_present() {
        use xmpp_parsers::jid::Jid;

        let mut config = test_config();
        config.allow_plaintext_fallback = true;

        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        // A stanza carrying both containers must be refused outright rather
        // than processed through whichever one the finder reaches first.
        let mut msg =
            xmpp_parsers::message::Message::chat(Some("bot@example.com".parse::<Jid>().unwrap()));
        msg.from = Some("alice@example.com/phone".parse::<Jid>().expect("valid jid"));
        msg.payloads.push(
            "<encrypted xmlns='eu.siacs.conversations.axolotl'><broken/></encrypted>"
                .parse::<Element>()
                .expect("valid xml"),
        );
        msg.payloads.push(
            "<encrypted xmlns='urn:xmpp:omemo:2'><header sid='7'/></encrypted>"
                .parse::<Element>()
                .expect("valid xml"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(rx.try_recv().is_err());
        let diagnostics = channel.omemo.diagnostics().await;
        let error = diagnostics
            .last_omemo_error
            .expect("last_omemo_error should be set");
        assert!(error.contains("unsupported namespace urn:xmpp:omemo:2"));
    }

    #[tokio::test]
    async fn foreign_namespace_payload_is_refused_in_an_unencrypted_groupchat() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::{Lang, MessageType};

        let mut config = test_config();
        config.allow_plaintext_fallback = true;

        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        // A groupchat in a room that does not require encryption takes the
        // plaintext branch, so without the refusal its body would be delivered
        // as cleartext even though the stanza is encrypted.
        let mut msg = xmpp_parsers::message::Message::groupchat(
            "room@conference.example.com".parse::<Jid>().unwrap(),
        );
        msg.from = Some(
            "room@conference.example.com/alice"
                .parse::<Jid>()
                .expect("valid jid"),
        );
        msg.type_ = MessageType::Groupchat;
        msg.bodies.insert(
            Lang::from(""),
            "this body must never be delivered".to_string(),
        );
        msg.payloads.push(
            "<encrypted xmlns='urn:monocles:omemo-pq:1'><header sid='7'/></encrypted>"
                .parse::<Element>()
                .expect("valid xml"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(
            rx.try_recv().is_err(),
            "a foreign-namespace encrypted payload must not be delivered as plaintext"
        );
        let diagnostics = channel.omemo.diagnostics().await;
        let error = diagnostics
            .last_omemo_error
            .expect("last_omemo_error should be set");
        assert!(error.contains("unsupported namespace urn:monocles:omemo-pq:1"));
    }

    #[tokio::test]
    async fn foreign_namespace_payload_is_refused_with_plaintext_fallback_disabled() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        // The refusal must not be an artefact of the plaintext fallback
        // setting: it precedes every branch, so it holds with the fallback
        // off too. Before the routing rule this stanza was not matched by the
        // payload finder at all and took the `else` branch, which was not
        // gated by `allow_plaintext_fallback` either.
        let mut config = test_config();
        config.allow_plaintext_fallback = false;

        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        let mut msg =
            xmpp_parsers::message::Message::chat(Some("bot@example.com".parse::<Jid>().unwrap()));
        msg.from = Some("alice@example.com/phone".parse::<Jid>().expect("valid jid"));
        msg.bodies.insert(
            Lang::from(""),
            "this body must never be delivered".to_string(),
        );
        msg.payloads.push(
            "<encrypted xmlns='urn:monocles:omemo-pq:1'><header sid='7'/></encrypted>"
                .parse::<Element>()
                .expect("valid xml"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        assert!(
            rx.try_recv().is_err(),
            "the refusal must not depend on allow_plaintext_fallback"
        );
        let diagnostics = channel.omemo.diagnostics().await;
        let error = diagnostics
            .last_omemo_error
            .expect("last_omemo_error should be set");
        assert!(error.contains("unsupported namespace urn:monocles:omemo-pq:1"));
    }

    #[test]
    fn payload_finders_separate_legacy_from_foreign_namespaces() {
        let legacy: Element = "<encrypted xmlns='eu.siacs.conversations.axolotl'/>"
            .parse()
            .expect("valid xml");
        let foreign: Element = "<encrypted xmlns='urn:monocles:omemo-pq:1'/>"
            .parse()
            .expect("valid xml");
        let unrelated: Element = "<x xmlns='urn:example:other'/>".parse().expect("valid xml");
        assert!(find_omemo_payload(std::slice::from_ref(&legacy)).is_some());
        assert!(find_foreign_omemo_payload(std::slice::from_ref(&legacy)).is_none());

        assert!(find_omemo_payload(std::slice::from_ref(&foreign)).is_none());
        assert!(find_foreign_omemo_payload(std::slice::from_ref(&foreign)).is_some());

        // An element that is not `<encrypted>` at all is neither.
        assert!(find_omemo_payload(std::slice::from_ref(&unrelated)).is_none());
        assert!(find_foreign_omemo_payload(std::slice::from_ref(&unrelated)).is_none());

        let both = [legacy.clone(), foreign.clone()];
        assert_eq!(
            find_omemo_payload(&both).map(|p| p.ns()),
            Some("eu.siacs.conversations.axolotl".to_string())
        );
        assert_eq!(
            find_foreign_omemo_payload(&both).map(|p| p.ns()),
            Some("urn:monocles:omemo-pq:1".to_string())
        );
    }

    #[tokio::test]
    async fn handle_direct_message_allows_preapproved_sender_from_pairing_store() {
        use xmpp_parsers::jid::Jid;
        use xmpp_parsers::message::Lang;

        let mut config = test_config();
        config.allow_from.clear();
        config.dm_policy = "pairing".to_string();

        let channel = XmppChannel::new(config.clone())
            .await
            .expect("channel initializes");
        let (tx, mut rx) = mpsc::channel(1);
        let (_pairing_dir, pairing_store) = temp_pairing_store();

        let request = pairing_store
            .upsert_request("xmpp", "eve@example.com", None)
            .expect("create pairing request");
        pairing_store
            .approve("xmpp", &request.code)
            .expect("approve pairing request");

        let mut msg = xmpp_parsers::message::Message::chat(
            "bot@example.com".parse::<Jid>().expect("valid bot jid"),
        )
        .with_body(Lang::from(""), "hello after pairing".to_string());
        msg.from = Some(
            "eve@example.com/phone"
                .parse::<Jid>()
                .expect("valid sender jid"),
        );

        handle_message_stanza(
            msg,
            &tx,
            &config,
            &channel.reply_targets,
            &channel.omemo,
            &channel.muc_participants,
            &channel.encrypted_room_states,
            &pairing_store,
            &channel.outbound_tx,
        )
        .await
        .expect("message handled");

        let incoming = rx.recv().await.expect("incoming message emitted");
        assert_eq!(incoming.user_id, "eve@example.com");
        assert_eq!(incoming.sender_id, "eve@example.com");
        assert_eq!(incoming.content, "hello after pairing");
    }
}
