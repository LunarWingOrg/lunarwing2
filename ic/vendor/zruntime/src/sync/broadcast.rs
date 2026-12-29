// Moved from the async-broadcast crate; see `LICENSE` for its copyright notices.

//! An async multi-producer multi-consumer broadcast channel that threads can share.
//!
//! Every receiver gets a clone of every message sent on the channel, so the message type must
//! implement [`Clone`].
//!
//! A channel has a [`Sender`] side and a [`Receiver`] side. Both can be cloned and shared among
//! threads.
//!
//! The channel holds at most a fixed number of messages, its capacity. A message stays in the
//! channel until each receiver it was sent to has received it or been dropped. When the channel is
//! full, [`Sender::broadcast`] waits for room. In overflow mode ([`Sender::set_overflow`]), it
//! removes the oldest message instead. A receiver that had not received that message then gets an
//! `Overflowed` error.
//!
//! The channel closes when all its senders are dropped, or when all its receivers are dropped. An
//! [`InactiveReceiver`] counts as a receiver here: it keeps the channel open. [`Sender::close`] and
//! [`Receiver::close`] also close the channel. A closed channel accepts no new messages, but
//! receivers can still receive the messages that are left.
//!
//! If every sender and receiver stays on one thread, use the channel of
//! [`zruntime::broadcast`](crate::broadcast). It has the same API, and costs less.
//!
//! # Examples
//!
//! ```
//! use std::num::NonZeroUsize;
//!
//! use futures::{executor::block_on, stream::StreamExt};
//! use zruntime::sync::broadcast::{TryRecvError, channel};
//!
//! block_on(async move {
//!     let (s1, mut r1) = channel(NonZeroUsize::new(2).unwrap());
//!     let s2 = s1.clone();
//!     let mut r2 = r1.clone();
//!
//!     // Send 2 messages from two different senders.
//!     s1.broadcast(7).await.unwrap();
//!     s2.broadcast(8).await.unwrap();
//!
//!     // The channel is at capacity now, so sending more messages fails.
//!     assert!(s2.try_broadcast(9).unwrap_err().is_full());
//!     assert!(s1.try_broadcast(10).unwrap_err().is_full());
//!
//!     // Receive messages with `next` from the `Stream` impl, or with `recv`.
//!     assert_eq!(r1.next().await.unwrap(), 7);
//!     assert_eq!(r1.recv().await.unwrap(), 8);
//!     assert_eq!(r2.next().await.unwrap(), 7);
//!     assert_eq!(r2.recv().await.unwrap(), 8);
//!
//!     // Both receivers got both messages, so the channel is empty.
//!     assert_eq!(r1.try_recv(), Err(TryRecvError::Empty));
//!     assert_eq!(r2.try_recv(), Err(TryRecvError::Empty));
//!
//!     // Drop both senders, which closes the channel.
//!     drop(s1);
//!     drop(s2);
//!
//!     assert_eq!(r1.try_recv(), Err(TryRecvError::Closed));
//!     assert_eq!(r2.try_recv(), Err(TryRecvError::Closed));
//! })
//! ```
//!
//! # Comparison with other crates
//!
//! * [`async-channel`] delivers each message to one receiver. This channel delivers each message to
//!   every receiver, by cloning it. The `sync::mpmc` module of this crate, built on [`Event`] like
//!   this one, is a channel of the first kind (it requires the `mpmc` feature).
//! * [`broadcaster`] has no sender and receiver split. Both sides use clones of one
//!   `BroadcastChannel`, and a message sent on one clone goes to all clones, including the sending
//!   one. Without the split, you often have to drain the channel on the sending side yourself.
//! * [`postage`] has a similar [broadcast API][pba]. It has no overflow mode and no inactive
//!   receivers, so a slow or inactive receiver can block the whole channel, and nothing can be done
//!   about that. It also offers many other kinds of channel. If you only need a broadcast channel,
//!   this module is probably the better choice.
//! * [`tokio::sync`] has a [broadcast channel][tbc] whose only behaviour is [overflow mode][tom]: a
//!   sender never waits for room. Here overflow mode is opt-in through [`Sender::set_overflow`],
//!   and by default a sender waits for room. Tokio has no equivalent of inactive receivers. Tokio's
//!   channel is part of a much larger crate, while this module needs only [`Event`] and the
//!   standard library, and no runtime.
//!
//! [`async-channel`]: https://crates.io/crates/async-channel
//! [`broadcaster`]: https://crates.io/crates/broadcaster
//! [`postage`]: https://crates.io/crates/postage
//! [pba]: https://docs.rs/postage/latest/postage/broadcast/fn.channel.html
//! [`tokio::sync`]: https://docs.rs/tokio/latest/tokio/sync/index.html
//! [tbc]: https://docs.rs/tokio/latest/tokio/sync/broadcast/index.html
//! [tom]: https://docs.rs/tokio/latest/tokio/sync/broadcast/index.html#lagging

use std::{
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
};

use futures_core::{ready, stream::Stream};

pub use crate::broadcast::{RecvError, SendError, TryRecvError, TrySendError};
use crate::{
    broadcast::state::{Notify, State},
    sync::{Event, EventListener},
};

/// Creates a broadcast channel that holds at most `cap` messages.
///
/// Returns the first [`Sender`] and [`Receiver`]. Clone them to get more.
///
/// # Examples
///
/// ```
/// # futures::executor::block_on(async {
/// use std::num::NonZeroUsize;
/// use zruntime::sync::broadcast::{TryRecvError, TrySendError, channel};
///
/// let (s, mut r1) = channel(NonZeroUsize::new(1).unwrap());
/// let mut r2 = r1.clone();
///
/// assert_eq!(s.broadcast(10).await, Ok(None));
/// assert_eq!(s.try_broadcast(20), Err(TrySendError::Full(20)));
///
/// assert_eq!(r1.recv().await, Ok(10));
/// assert_eq!(r2.recv().await, Ok(10));
/// assert_eq!(r1.try_recv(), Err(TryRecvError::Empty));
/// assert_eq!(r2.try_recv(), Err(TryRecvError::Empty));
/// # });
/// ```
pub fn channel<T>(cap: NonZeroUsize) -> (Sender<T>, Receiver<T>) {
    let channel = Arc::new(Channel {
        state: Mutex::new(State::new(cap)),
        send_ops: Event::new(),
        recv_ops: Event::new(),
    });

    let s = Sender {
        channel: channel.clone(),
    };
    let r = Receiver {
        channel,
        pos: 0,
        listener: None,
    };

    (s, r)
}

/// The sending side of a broadcast channel.
///
/// Senders can be cloned and shared among threads. The channel closes when all its senders are
/// dropped, or when [`Sender::close`] is called.
#[derive(Debug)]
pub struct Sender<T> {
    channel: Arc<Channel<T>>,
}

impl<T> Sender<T> {
    /// The channel's capacity.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel::<i32>(NonZeroUsize::new(5).unwrap());
    /// assert_eq!(s.capacity().get(), 5);
    /// ```
    pub fn capacity(&self) -> NonZeroUsize {
        lock(&self.channel.state).capacity()
    }

    /// Sets the capacity of the channel.
    ///
    /// If `new_cap` is less than the number of messages in the channel, the oldest messages are
    /// dropped to fit. A receiver that had not received them gets [`RecvError::Overflowed`] or
    /// [`TryRecvError::Overflowed`].
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{TryRecvError, TrySendError, channel};
    ///
    /// let (mut s, mut r) = channel::<i32>(NonZeroUsize::new(3).unwrap());
    /// assert_eq!(s.capacity().get(), 3);
    /// s.try_broadcast(1).unwrap();
    /// s.try_broadcast(2).unwrap();
    /// s.try_broadcast(3).unwrap();
    ///
    /// s.set_capacity(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(s.capacity().get(), 1);
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Overflowed(2)));
    /// assert_eq!(r.try_recv().unwrap(), 3);
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Empty));
    /// s.try_broadcast(1).unwrap();
    /// assert_eq!(s.try_broadcast(2), Err(TrySendError::Full(2)));
    ///
    /// s.set_capacity(NonZeroUsize::new(2).unwrap());
    /// assert_eq!(s.capacity().get(), 2);
    /// s.try_broadcast(2).unwrap();
    /// assert_eq!(s.try_broadcast(2), Err(TrySendError::Full(2)));
    /// ```
    pub fn set_capacity(&mut self, new_cap: NonZeroUsize) {
        self.channel.set_capacity(new_cap);
    }

    /// Whether overflow mode is enabled on this channel.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel::<i32>(NonZeroUsize::new(5).unwrap());
    /// assert!(!s.overflow());
    /// ```
    pub fn overflow(&self) -> bool {
        lock(&self.channel.state).overflow()
    }

    /// Turns overflow mode on or off. It is off by default.
    ///
    /// In overflow mode, broadcasting to a full channel succeeds. The oldest message is removed to
    /// make room and returned to the caller. A receiver that had not received the removed message
    /// gets [`RecvError::Overflowed`] or [`TryRecvError::Overflowed`]. Turning overflow mode on
    /// also releases senders that are waiting for room: they send their message.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{TryRecvError, TrySendError, channel};
    ///
    /// let (mut s, mut r) = channel::<i32>(NonZeroUsize::new(2).unwrap());
    /// s.try_broadcast(1).unwrap();
    /// s.try_broadcast(2).unwrap();
    /// assert_eq!(s.try_broadcast(3), Err(TrySendError::Full(3)));
    /// s.set_overflow(true);
    /// assert_eq!(s.try_broadcast(3).unwrap(), Some(1));
    /// assert_eq!(s.try_broadcast(4).unwrap(), Some(2));
    ///
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Overflowed(2)));
    /// assert_eq!(r.try_recv().unwrap(), 3);
    /// assert_eq!(r.try_recv().unwrap(), 4);
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Empty));
    /// ```
    pub fn set_overflow(&mut self, overflow: bool) {
        self.channel.set_overflow(overflow);
    }

    /// Whether [`Sender::broadcast`] waits when there are no active receivers. The default is
    /// `true`.
    ///
    /// If `false`, [`Sender::broadcast`] fails with a [`SendError`] instead.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _) = channel::<i32>(NonZeroUsize::new(5).unwrap());
    /// assert!(s.await_active());
    /// ```
    pub fn await_active(&self) -> bool {
        lock(&self.channel.state).await_active()
    }

    /// Sets whether [`Sender::broadcast`] waits when there are no active receivers. The default is
    /// `true`.
    ///
    /// If set to `false`, [`Sender::broadcast`] fails with a [`SendError`] as soon as there is no
    /// active receiver. This includes senders that are already waiting for one.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{SendError, channel};
    ///
    /// let (mut s, r) = channel::<i32>(NonZeroUsize::new(2).unwrap());
    /// s.broadcast(1).await.unwrap();
    ///
    /// // The inactive receiver keeps the channel open, but there is no active one.
    /// let _inactive = r.deactivate();
    /// s.set_await_active(false);
    /// assert_eq!(s.broadcast(2).await, Err(SendError(2)));
    /// assert!(!s.is_closed());
    /// # });
    /// ```
    pub fn set_await_active(&mut self, await_active: bool) {
        self.channel.set_await_active(await_active);
    }

    /// Closes the channel.
    ///
    /// Returns `true` if this call closed the channel, and `false` if it was already closed.
    ///
    /// Receivers can still receive the messages that are left.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{RecvError, channel};
    ///
    /// let (s, mut r) = channel(NonZeroUsize::new(1).unwrap());
    /// s.broadcast(1).await.unwrap();
    /// assert!(s.close());
    ///
    /// assert_eq!(r.recv().await.unwrap(), 1);
    /// assert_eq!(r.recv().await, Err(RecvError::Closed));
    /// # });
    /// ```
    pub fn close(&self) -> bool {
        self.channel.close()
    }

    /// Whether the channel is closed.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert!(!s.is_closed());
    ///
    /// drop(r);
    /// assert!(s.is_closed());
    /// # });
    /// ```
    pub fn is_closed(&self) -> bool {
        lock(&self.channel.state).is_closed()
    }

    /// Whether the channel is empty.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel(NonZeroUsize::new(1).unwrap());
    ///
    /// assert!(s.is_empty());
    /// let _ = s.broadcast(1).await;
    /// assert!(!s.is_empty());
    /// # });
    /// ```
    pub fn is_empty(&self) -> bool {
        lock(&self.channel.state).is_empty()
    }

    /// Whether the channel is full.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel(NonZeroUsize::new(1).unwrap());
    ///
    /// assert!(!s.is_full());
    /// let _ = s.broadcast(1).await;
    /// assert!(s.is_full());
    /// # });
    /// ```
    pub fn is_full(&self) -> bool {
        lock(&self.channel.state).is_full()
    }

    /// The number of messages in the channel.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel(NonZeroUsize::new(2).unwrap());
    /// assert_eq!(s.len(), 0);
    ///
    /// let _ = s.broadcast(1).await;
    /// let _ = s.broadcast(2).await;
    /// assert_eq!(s.len(), 2);
    /// # });
    /// ```
    pub fn len(&self) -> usize {
        lock(&self.channel.state).len()
    }

    /// The number of active receivers.
    ///
    /// Inactive receivers are not counted. Use [`Sender::inactive_receiver_count`] for those.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(s.receiver_count(), 1);
    /// let r = r.deactivate();
    /// assert_eq!(s.receiver_count(), 0);
    ///
    /// let _r2 = r.activate_cloned();
    /// assert_eq!(r.receiver_count(), 1);
    /// assert_eq!(r.inactive_receiver_count(), 1);
    /// ```
    pub fn receiver_count(&self) -> usize {
        lock(&self.channel.state).receiver_count()
    }

    /// The number of inactive receivers for the channel.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(s.receiver_count(), 1);
    /// let r = r.deactivate();
    /// assert_eq!(s.receiver_count(), 0);
    ///
    /// let _r2 = r.activate_cloned();
    /// assert_eq!(r.receiver_count(), 1);
    /// assert_eq!(r.inactive_receiver_count(), 1);
    /// ```
    pub fn inactive_receiver_count(&self) -> usize {
        lock(&self.channel.state).inactive_receiver_count()
    }

    /// The number of senders for the channel.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(s.sender_count(), 1);
    ///
    /// let _s2 = s.clone();
    /// assert_eq!(s.sender_count(), 2);
    /// # });
    /// ```
    pub fn sender_count(&self) -> usize {
        lock(&self.channel.state).sender_count()
    }

    /// Creates a new [`Receiver`] for this channel.
    ///
    /// The new receiver starts with no messages available. This does not reopen a channel that
    /// closed because all its receivers were dropped.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{RecvError, channel};
    ///
    /// let (s, mut r1) = channel(NonZeroUsize::new(2).unwrap());
    ///
    /// assert_eq!(s.broadcast(1).await, Ok(None));
    ///
    /// let mut r2 = s.new_receiver();
    ///
    /// assert_eq!(s.broadcast(2).await, Ok(None));
    /// drop(s);
    ///
    /// assert_eq!(r1.recv().await, Ok(1));
    /// assert_eq!(r1.recv().await, Ok(2));
    /// assert_eq!(r1.recv().await, Err(RecvError::Closed));
    ///
    /// assert_eq!(r2.recv().await, Ok(2));
    /// assert_eq!(r2.recv().await, Err(RecvError::Closed));
    /// # });
    /// ```
    pub fn new_receiver(&self) -> Receiver<T> {
        self.channel.new_receiver()
    }
}

impl<T: Clone> Sender<T> {
    /// Broadcasts `msg` to every receiver.
    ///
    /// The returned future waits while the channel is full. It resolves to `Ok(None)` once the
    /// message is sent. In overflow mode ([`Sender::set_overflow`]), a full channel does not make
    /// it wait. It removes the oldest message to make room, and resolves to `Ok(Some(oldest))`.
    ///
    /// It also waits while there are only inactive receivers, until an active one exists. If
    /// [`Sender::set_await_active`] turned that off, it fails immediately instead.
    ///
    /// # Errors
    ///
    /// Fails with a [`SendError`], which holds the message, if:
    ///
    /// * The channel is closed.
    /// * There are no active receivers and waiting for one is turned off.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves does not send the message.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{SendError, channel};
    ///
    /// let (s, r) = channel(NonZeroUsize::new(1).unwrap());
    ///
    /// assert_eq!(s.broadcast(1).await, Ok(None));
    /// drop(r);
    /// assert_eq!(s.broadcast(2).await, Err(SendError(2)));
    /// # });
    /// ```
    pub fn broadcast(&self, msg: T) -> Send<'_, T> {
        Send {
            sender: self,
            listener: None,
            msg: Some(msg),
        }
    }

    /// Broadcasts `msg` to every receiver without waiting.
    ///
    /// Returns `Ok(None)` if the message is sent. In overflow mode ([`Sender::set_overflow`]), a
    /// full channel is not an error. The oldest message is removed to make room and returned as
    /// `Ok(Some(oldest))`.
    ///
    /// # Errors
    ///
    /// Each error holds the message that was not sent:
    ///
    /// * [`TrySendError::Closed`] if the channel is closed.
    /// * [`TrySendError::Inactive`] if there are only inactive receivers.
    /// * [`TrySendError::Full`] if the channel is full and overflow mode is off.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{TrySendError, channel};
    ///
    /// let (s, r) = channel(NonZeroUsize::new(1).unwrap());
    ///
    /// assert_eq!(s.try_broadcast(1), Ok(None));
    /// assert_eq!(s.try_broadcast(2), Err(TrySendError::Full(2)));
    ///
    /// drop(r);
    /// assert_eq!(s.try_broadcast(3), Err(TrySendError::Closed(3)));
    /// ```
    pub fn try_broadcast(&self, msg: T) -> Result<Option<T>, TrySendError<T>> {
        let removed = lock(&self.channel.state).send(msg)?;

        self.channel.recv_ops.notify_unfenced(usize::MAX);

        Ok(removed)
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let notify = lock(&self.channel.state).remove_sender();

        self.channel.notify(notify);
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        lock(&self.channel.state).add_sender();

        Sender {
            channel: self.channel.clone(),
        }
    }
}

/// The receiving side of a broadcast channel.
///
/// Receivers can be cloned and shared among threads. The channel closes when all its receivers are
/// dropped, unless an [`InactiveReceiver`] still exists. To keep the channel open without being
/// able to receive, call [`Receiver::deactivate`].
///
/// `Receiver` implements [`Stream`]. The stream yields each message, silently skips messages that
/// it missed because they were dropped, and ends once the channel is closed and no messages are
/// left. To learn about missed messages, use [`Receiver::recv`], [`Receiver::try_recv`] or
/// [`Receiver::poll_recv`].
#[derive(Debug)]
pub struct Receiver<T> {
    channel: Arc<Channel<T>>,
    pos: u64,

    /// Listens for a send or close event to unblock this stream.
    listener: Option<EventListener>,
}

impl<T> Receiver<T> {
    /// The channel's capacity.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (_s, r) = channel::<i32>(NonZeroUsize::new(5).unwrap());
    /// assert_eq!(r.capacity().get(), 5);
    /// ```
    pub fn capacity(&self) -> NonZeroUsize {
        lock(&self.channel.state).capacity()
    }

    /// Sets the capacity of the channel.
    ///
    /// If `new_cap` is less than the number of messages in the channel, the oldest messages are
    /// dropped to fit. A receiver that had not received them gets [`RecvError::Overflowed`] or
    /// [`TryRecvError::Overflowed`].
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{TryRecvError, TrySendError, channel};
    ///
    /// let (s, mut r) = channel::<i32>(NonZeroUsize::new(3).unwrap());
    /// assert_eq!(r.capacity().get(), 3);
    /// s.try_broadcast(1).unwrap();
    /// s.try_broadcast(2).unwrap();
    /// s.try_broadcast(3).unwrap();
    ///
    /// r.set_capacity(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(r.capacity().get(), 1);
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Overflowed(2)));
    /// assert_eq!(r.try_recv().unwrap(), 3);
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Empty));
    /// s.try_broadcast(1).unwrap();
    /// assert_eq!(s.try_broadcast(2), Err(TrySendError::Full(2)));
    ///
    /// r.set_capacity(NonZeroUsize::new(2).unwrap());
    /// assert_eq!(r.capacity().get(), 2);
    /// s.try_broadcast(2).unwrap();
    /// assert_eq!(s.try_broadcast(2), Err(TrySendError::Full(2)));
    /// ```
    pub fn set_capacity(&mut self, new_cap: NonZeroUsize) {
        self.channel.set_capacity(new_cap);
    }

    /// Whether overflow mode is enabled on this channel.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (_s, r) = channel::<i32>(NonZeroUsize::new(5).unwrap());
    /// assert!(!r.overflow());
    /// ```
    pub fn overflow(&self) -> bool {
        lock(&self.channel.state).overflow()
    }

    /// Turns overflow mode on or off. It is off by default.
    ///
    /// In overflow mode, broadcasting to a full channel succeeds. The oldest message is removed to
    /// make room and returned to the caller. A receiver that had not received the removed message
    /// gets [`RecvError::Overflowed`] or [`TryRecvError::Overflowed`]. Turning overflow mode on
    /// also releases senders that are waiting for room: they send their message.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{TryRecvError, TrySendError, channel};
    ///
    /// let (s, mut r) = channel::<i32>(NonZeroUsize::new(2).unwrap());
    /// s.try_broadcast(1).unwrap();
    /// s.try_broadcast(2).unwrap();
    /// assert_eq!(s.try_broadcast(3), Err(TrySendError::Full(3)));
    /// r.set_overflow(true);
    /// assert_eq!(s.try_broadcast(3).unwrap(), Some(1));
    /// assert_eq!(s.try_broadcast(4).unwrap(), Some(2));
    ///
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Overflowed(2)));
    /// assert_eq!(r.try_recv().unwrap(), 3);
    /// assert_eq!(r.try_recv().unwrap(), 4);
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Empty));
    /// ```
    pub fn set_overflow(&mut self, overflow: bool) {
        self.channel.set_overflow(overflow);
    }

    /// Whether [`Sender::broadcast`] waits when there are no active receivers. The default is
    /// `true`.
    ///
    /// If `false`, [`Sender::broadcast`] fails with a [`SendError`] instead.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (_, r) = channel::<i32>(NonZeroUsize::new(5).unwrap());
    /// assert!(r.await_active());
    /// ```
    pub fn await_active(&self) -> bool {
        lock(&self.channel.state).await_active()
    }

    /// Sets whether [`Sender::broadcast`] waits when there are no active receivers. The default is
    /// `true`.
    ///
    /// If set to `false`, [`Sender::broadcast`] fails with a [`SendError`] as soon as there is no
    /// active receiver. This includes senders that are already waiting for one.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{SendError, channel};
    ///
    /// let (s, mut r) = channel::<i32>(NonZeroUsize::new(2).unwrap());
    /// s.broadcast(1).await.unwrap();
    ///
    /// r.set_await_active(false);
    /// // The inactive receiver keeps the channel open, but there is no active one.
    /// let _inactive = r.deactivate();
    /// assert_eq!(s.broadcast(2).await, Err(SendError(2)));
    /// assert!(!s.is_closed());
    /// # });
    /// ```
    pub fn set_await_active(&mut self, await_active: bool) {
        self.channel.set_await_active(await_active);
    }

    /// Closes the channel.
    ///
    /// Returns `true` if this call closed the channel, and `false` if it was already closed.
    ///
    /// Receivers can still receive the messages that are left.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{RecvError, channel};
    ///
    /// let (s, mut r) = channel(NonZeroUsize::new(1).unwrap());
    /// s.broadcast(1).await.unwrap();
    /// assert!(s.close());
    ///
    /// assert_eq!(r.recv().await.unwrap(), 1);
    /// assert_eq!(r.recv().await, Err(RecvError::Closed));
    /// # });
    /// ```
    pub fn close(&self) -> bool {
        self.channel.close()
    }

    /// Whether the channel is closed.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert!(!s.is_closed());
    ///
    /// drop(r);
    /// assert!(s.is_closed());
    /// # });
    /// ```
    pub fn is_closed(&self) -> bool {
        lock(&self.channel.state).is_closed()
    }

    /// Whether the channel is empty.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel(NonZeroUsize::new(1).unwrap());
    ///
    /// assert!(s.is_empty());
    /// let _ = s.broadcast(1).await;
    /// assert!(!s.is_empty());
    /// # });
    /// ```
    pub fn is_empty(&self) -> bool {
        lock(&self.channel.state).is_empty()
    }

    /// Whether the channel is full.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel(NonZeroUsize::new(1).unwrap());
    ///
    /// assert!(!s.is_full());
    /// let _ = s.broadcast(1).await;
    /// assert!(s.is_full());
    /// # });
    /// ```
    pub fn is_full(&self) -> bool {
        lock(&self.channel.state).is_full()
    }

    /// The number of messages in the channel.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel(NonZeroUsize::new(2).unwrap());
    /// assert_eq!(s.len(), 0);
    ///
    /// let _ = s.broadcast(1).await;
    /// let _ = s.broadcast(2).await;
    /// assert_eq!(s.len(), 2);
    /// # });
    /// ```
    pub fn len(&self) -> usize {
        lock(&self.channel.state).len()
    }

    /// The number of active receivers.
    ///
    /// Inactive receivers are not counted. Use [`Receiver::inactive_receiver_count`] for those.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(s.receiver_count(), 1);
    /// let r = r.deactivate();
    /// assert_eq!(s.receiver_count(), 0);
    ///
    /// let _r2 = r.activate_cloned();
    /// assert_eq!(r.receiver_count(), 1);
    /// assert_eq!(r.inactive_receiver_count(), 1);
    /// ```
    pub fn receiver_count(&self) -> usize {
        lock(&self.channel.state).receiver_count()
    }

    /// The number of inactive receivers for the channel.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(s.receiver_count(), 1);
    /// let r = r.deactivate();
    /// assert_eq!(s.receiver_count(), 0);
    ///
    /// let _r2 = r.activate_cloned();
    /// assert_eq!(r.receiver_count(), 1);
    /// assert_eq!(r.inactive_receiver_count(), 1);
    /// ```
    pub fn inactive_receiver_count(&self) -> usize {
        lock(&self.channel.state).inactive_receiver_count()
    }

    /// The number of senders for the channel.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, _r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(s.sender_count(), 1);
    ///
    /// let _s2 = s.clone();
    /// assert_eq!(s.sender_count(), 2);
    /// # });
    /// ```
    pub fn sender_count(&self) -> usize {
        lock(&self.channel.state).sender_count()
    }

    /// Converts this receiver into an [`InactiveReceiver`].
    ///
    /// An inactive receiver cannot receive messages. It only keeps the channel open when no active
    /// receivers are left. Convert it back with [`InactiveReceiver::activate`] or
    /// [`InactiveReceiver::activate_cloned`].
    ///
    /// While only inactive receivers exist, [`Sender::try_broadcast`] fails with
    /// [`TrySendError::Inactive`]. [`Sender::broadcast`] waits for an active receiver, unless
    /// [`Sender::set_await_active`] turned that off.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{TrySendError, channel};
    ///
    /// let (s, r) = channel(NonZeroUsize::new(1).unwrap());
    /// let inactive = r.deactivate();
    /// assert_eq!(s.try_broadcast(10), Err(TrySendError::Inactive(10)));
    ///
    /// let mut r = inactive.activate();
    /// assert_eq!(s.broadcast(10).await, Ok(None));
    /// assert_eq!(r.recv().await, Ok(10));
    /// # });
    /// ```
    pub fn deactivate(self) -> InactiveReceiver<T> {
        // Drop::drop impl of Receiver will take care of `receiver_count`.
        lock(&self.channel.state).add_inactive_receiver();

        InactiveReceiver {
            channel: self.channel.clone(),
        }
    }
}

impl<T: Clone> Receiver<T> {
    /// Receives the next message for this receiver, waiting for one if there is none.
    ///
    /// # Errors
    ///
    /// * [`RecvError::Closed`] if the channel is closed and no messages are left for this receiver.
    ///   A closed channel still delivers the messages that are left.
    /// * [`RecvError::Overflowed`] if messages were dropped from the channel before this receiver
    ///   got to them, in overflow mode or after a capacity reduction. It holds the number of missed
    ///   messages. The receiver then continues from the oldest message still in the channel.
    ///
    /// # Panics
    ///
    /// Panics if `T::clone` panics. This receiver loses that message, the panic reaches the caller,
    /// and the channel stays usable.
    ///
    /// `T::clone` must not use this channel, not even to clone or drop a [`Sender`] of it that the
    /// message holds: that can deadlock.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves loses no message.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{RecvError, channel};
    ///
    /// let (s, mut r1) = channel(NonZeroUsize::new(1).unwrap());
    /// let mut r2 = r1.clone();
    ///
    /// assert_eq!(s.broadcast(1).await, Ok(None));
    /// drop(s);
    ///
    /// assert_eq!(r1.recv().await, Ok(1));
    /// assert_eq!(r1.recv().await, Err(RecvError::Closed));
    /// assert_eq!(r2.recv().await, Ok(1));
    /// assert_eq!(r2.recv().await, Err(RecvError::Closed));
    /// # });
    /// ```
    pub fn recv(&mut self) -> Recv<'_, T> {
        Recv {
            receiver: self,
            listener: None,
        }
    }

    /// Receives the next message for this receiver without waiting.
    ///
    /// # Errors
    ///
    /// * [`TryRecvError::Empty`] if there is no message for this receiver yet and the channel is
    ///   not closed.
    /// * [`TryRecvError::Closed`] if the channel is closed and no messages are left for this
    ///   receiver. A closed channel still delivers the messages that are left.
    /// * [`TryRecvError::Overflowed`] if messages were dropped from the channel before this
    ///   receiver got to them, in overflow mode or after a capacity reduction. It holds the number
    ///   of missed messages. The receiver then continues from the oldest message still in the
    ///   channel.
    ///
    /// # Panics
    ///
    /// Panics if `T::clone` panics. This receiver loses that message, the panic reaches the caller,
    /// and the channel stays usable.
    ///
    /// `T::clone` must not use this channel, not even to clone or drop a [`Sender`] of it that the
    /// message holds: that can deadlock.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{TryRecvError, channel};
    ///
    /// let (s, mut r1) = channel(NonZeroUsize::new(1).unwrap());
    /// let mut r2 = r1.clone();
    /// assert_eq!(s.broadcast(1).await, Ok(None));
    ///
    /// assert_eq!(r1.try_recv(), Ok(1));
    /// assert_eq!(r1.try_recv(), Err(TryRecvError::Empty));
    /// assert_eq!(r2.try_recv(), Ok(1));
    /// assert_eq!(r2.try_recv(), Err(TryRecvError::Empty));
    ///
    /// drop(s);
    /// assert_eq!(r1.try_recv(), Err(TryRecvError::Closed));
    /// assert_eq!(r2.try_recv(), Err(TryRecvError::Closed));
    /// # });
    /// ```
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        let (msg, notify) = lock(&self.channel.state).recv(&mut self.pos)?;

        self.channel.notify(notify);

        Ok(msg)
    }

    /// Creates a new [`Sender`] for this channel.
    ///
    /// This does not reopen a channel that closed because all its senders were dropped.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{RecvError, channel};
    ///
    /// let (s1, mut r) = channel(NonZeroUsize::new(2).unwrap());
    ///
    /// assert_eq!(s1.broadcast(1).await, Ok(None));
    ///
    /// let s2 = r.new_sender();
    ///
    /// assert_eq!(s2.broadcast(2).await, Ok(None));
    /// drop(s1);
    /// drop(s2);
    ///
    /// assert_eq!(r.recv().await, Ok(1));
    /// assert_eq!(r.recv().await, Ok(2));
    /// assert_eq!(r.recv().await, Err(RecvError::Closed));
    /// # });
    /// ```
    pub fn new_sender(&self) -> Sender<T> {
        lock(&self.channel.state).add_sender();

        Sender {
            channel: self.channel.clone(),
        }
    }

    /// Creates a new [`Receiver`] for this channel.
    ///
    /// Unlike [`Receiver::clone`], the new receiver starts with no messages available. This is
    /// slightly faster than a real clone.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{RecvError, channel};
    ///
    /// let (s, mut r1) = channel(NonZeroUsize::new(2).unwrap());
    ///
    /// assert_eq!(s.broadcast(1).await, Ok(None));
    ///
    /// let mut r2 = r1.new_receiver();
    ///
    /// assert_eq!(s.broadcast(2).await, Ok(None));
    /// drop(s);
    ///
    /// assert_eq!(r1.recv().await, Ok(1));
    /// assert_eq!(r1.recv().await, Ok(2));
    /// assert_eq!(r1.recv().await, Err(RecvError::Closed));
    ///
    /// assert_eq!(r2.recv().await, Ok(2));
    /// assert_eq!(r2.recv().await, Err(RecvError::Closed));
    /// # });
    /// ```
    pub fn new_receiver(&self) -> Self {
        self.channel.new_receiver()
    }

    /// Polls for the next message for this receiver.
    ///
    /// This is [`Receiver::recv`] as a poll method. It is useful for stream implementations built
    /// on a [`Receiver`] that need to know about overflow. Prefer [`Receiver::recv`] otherwise.
    ///
    /// The result is:
    ///
    /// * `Poll::Ready(Some(Ok(msg)))` for a message.
    /// * `Poll::Ready(Some(Err(RecvError::Overflowed(n))))` if `n` messages were dropped before
    ///   this receiver got to them. The receiver then continues from the oldest message still in
    ///   the channel.
    /// * `Poll::Ready(None)` if the channel is closed and no messages are left for this receiver. A
    ///   closed channel is never reported as `Err(RecvError::Closed)`.
    /// * `Poll::Pending` otherwise. The task is woken when a message arrives or the channel closes.
    ///
    /// # Panics
    ///
    /// Panics if `T::clone` panics, as [`Receiver::try_recv`] does.
    ///
    /// # Examples
    ///
    /// A stream built on a [`Receiver`] with [`Receiver::poll_recv`]. Unlike the `Stream`
    /// implementation of [`Receiver`], which skips missed messages, it reports them as an error.
    ///
    /// ```
    /// use std::{
    ///     pin::Pin,
    ///     task::{Context, Poll},
    /// };
    ///
    /// use futures_core::Stream;
    /// use zruntime::sync::broadcast::{Receiver, RecvError};
    ///
    /// struct MyStream(Receiver<i32>);
    ///
    /// impl Stream for MyStream {
    ///     type Item = Result<i32, RecvError>;
    ///     fn poll_next(
    ///         mut self: Pin<&mut Self>,
    ///         cx: &mut Context<'_>,
    ///     ) -> Poll<Option<Self::Item>> {
    ///         self.0.poll_recv(cx)
    ///     }
    /// }
    /// ```
    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<T, RecvError>>> {
        loop {
            // If this stream is listening for events, first wait for a notification.
            if let Some(listener) = self.listener.as_mut() {
                ready!(Pin::new(listener).poll(cx));
                self.listener = None;
            }

            loop {
                // Attempt to receive a message.
                match self.try_recv() {
                    Ok(msg) => {
                        // The stream is not blocked on an event - drop the listener.
                        self.listener = None;
                        return Poll::Ready(Some(Ok(msg)));
                    }
                    Err(TryRecvError::Closed) => {
                        // The stream is not blocked on an event - drop the listener.
                        self.listener = None;
                        return Poll::Ready(None);
                    }
                    Err(TryRecvError::Overflowed(n)) => {
                        // The stream is not blocked on an event - drop the listener.
                        self.listener = None;
                        return Poll::Ready(Some(Err(RecvError::Overflowed(n))));
                    }
                    Err(TryRecvError::Empty) => {}
                }

                // Receiving failed - now start listening for notifications or wait for one.
                match self.listener.as_mut() {
                    None => {
                        // Start listening and then try receiving again.
                        self.listener = Some(self.channel.recv_ops.listen_unfenced());
                    }
                    Some(_) => {
                        // Go back to the outer loop to poll the listener.
                        break;
                    }
                }
            }
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        // The messages that this receiver was the last to want are dropped after the notification,
        // so that a message whose `Drop` panics cannot keep a sender from being woken. A panic in
        // a waker drops them as it unwinds.
        let (notify, _last) = lock(&self.channel.state).remove_receiver(self.pos);

        self.channel.notify(notify);
    }
}

impl<T> Clone for Receiver<T> {
    /// Creates a [`Receiver`] that has the same messages queued as this one.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{RecvError, channel};
    ///
    /// let (s, mut r1) = channel(NonZeroUsize::new(1).unwrap());
    ///
    /// assert_eq!(s.broadcast(1).await, Ok(None));
    /// drop(s);
    ///
    /// let mut r2 = r1.clone();
    ///
    /// assert_eq!(r1.recv().await, Ok(1));
    /// assert_eq!(r1.recv().await, Err(RecvError::Closed));
    /// assert_eq!(r2.recv().await, Ok(1));
    /// assert_eq!(r2.recv().await, Err(RecvError::Closed));
    /// # });
    /// ```
    fn clone(&self) -> Self {
        lock(&self.channel.state).add_receiver_at(self.pos);

        Receiver {
            channel: self.channel.clone(),
            pos: self.pos,
            listener: None,
        }
    }
}

impl<T: Clone> Stream for Receiver<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match ready!(self.poll_recv(cx)) {
                Some(Ok(val)) => return Poll::Ready(Some(val)),
                // If overflowed, we expect future operations to succeed so try again.
                Some(Err(RecvError::Overflowed(_))) => continue,
                // RecvError::Closed should never appear here, but handle it anyway.
                None | Some(Err(RecvError::Closed)) => return Poll::Ready(None),
            }
        }
    }
}

impl<T: Clone> futures_core::stream::FusedStream for Receiver<T> {
    fn is_terminated(&self) -> bool {
        // Whether nothing is left for this receiver, and not for all of them: `poll_next` ends the
        // stream as soon as this receiver has taken its last message, while the others may still
        // hold theirs. Messages it missed are skipped, as `poll_next` does.
        lock(&self.channel.state).is_drained_at(self.pos)
    }
}

/// A receiver that cannot receive messages.
///
/// An inactive receiver only keeps the channel open when no active receivers exist. Create one with
/// [`Receiver::deactivate`].
#[derive(Debug)]
pub struct InactiveReceiver<T> {
    channel: Arc<Channel<T>>,
}

impl<T> InactiveReceiver<T> {
    /// Converts this inactive receiver into an active [`Receiver`].
    ///
    /// The receiver starts with no messages available. This consumes `self`. Use
    /// [`InactiveReceiver::activate_cloned`] to keep `self`.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{TrySendError, channel};
    ///
    /// let (s, r) = channel(NonZeroUsize::new(1).unwrap());
    /// let inactive = r.deactivate();
    /// assert_eq!(s.try_broadcast(10), Err(TrySendError::Inactive(10)));
    ///
    /// let mut r = inactive.activate();
    /// assert_eq!(s.try_broadcast(10), Ok(None));
    /// assert_eq!(r.try_recv(), Ok(10));
    /// ```
    pub fn activate(self) -> Receiver<T> {
        self.activate_cloned()
    }

    /// Creates an active [`Receiver`] for the channel.
    ///
    /// The receiver starts with no messages available.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{TrySendError, channel};
    ///
    /// let (s, r) = channel(NonZeroUsize::new(1).unwrap());
    /// let inactive = r.deactivate();
    /// assert_eq!(s.try_broadcast(10), Err(TrySendError::Inactive(10)));
    ///
    /// let mut r = inactive.activate_cloned();
    /// assert_eq!(s.try_broadcast(10), Ok(None));
    /// assert_eq!(r.try_recv(), Ok(10));
    /// ```
    pub fn activate_cloned(&self) -> Receiver<T> {
        self.channel.new_receiver()
    }

    /// The channel's capacity.
    ///
    /// See [`Receiver::capacity`] for examples.
    pub fn capacity(&self) -> NonZeroUsize {
        lock(&self.channel.state).capacity()
    }

    /// Sets the capacity of the channel.
    ///
    /// If `new_cap` is less than the number of messages in the channel, the oldest messages are
    /// dropped to fit. A receiver that had not received them gets [`RecvError::Overflowed`] or
    /// [`TryRecvError::Overflowed`].
    ///
    /// See [`Receiver::set_capacity`] for examples.
    pub fn set_capacity(&mut self, new_cap: NonZeroUsize) {
        self.channel.set_capacity(new_cap);
    }

    /// Whether overflow mode is enabled on this channel.
    ///
    /// See [`Receiver::overflow`] for examples.
    pub fn overflow(&self) -> bool {
        lock(&self.channel.state).overflow()
    }

    /// Turns overflow mode on or off. It is off by default.
    ///
    /// In overflow mode, broadcasting to a full channel succeeds. The oldest message is removed to
    /// make room and returned to the caller. A receiver that had not received the removed message
    /// gets [`RecvError::Overflowed`] or [`TryRecvError::Overflowed`]. Turning overflow mode on
    /// also releases senders that are waiting for room: they send their message.
    ///
    /// See [`Receiver::set_overflow`] for examples.
    pub fn set_overflow(&mut self, overflow: bool) {
        self.channel.set_overflow(overflow);
    }

    /// Whether [`Sender::broadcast`] waits when there are no active receivers. The default is
    /// `true`.
    ///
    /// If `false`, [`Sender::broadcast`] fails with a [`SendError`] instead.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (_, r) = channel::<i32>(NonZeroUsize::new(5).unwrap());
    /// let r = r.deactivate();
    /// assert!(r.await_active());
    /// ```
    pub fn await_active(&self) -> bool {
        lock(&self.channel.state).await_active()
    }

    /// Sets whether [`Sender::broadcast`] waits when there are no active receivers. The default is
    /// `true`.
    ///
    /// If set to `false`, [`Sender::broadcast`] fails with a [`SendError`] as soon as there is no
    /// active receiver. This includes senders that are already waiting for one.
    ///
    /// # Examples
    ///
    /// ```
    /// # futures::executor::block_on(async {
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::{SendError, channel};
    ///
    /// let (s, r) = channel::<i32>(NonZeroUsize::new(2).unwrap());
    /// s.broadcast(1).await.unwrap();
    ///
    /// let mut inactive = r.deactivate();
    /// inactive.set_await_active(false);
    /// assert_eq!(s.broadcast(2).await, Err(SendError(2)));
    /// assert!(!s.is_closed());
    /// # });
    /// ```
    pub fn set_await_active(&mut self, await_active: bool) {
        self.channel.set_await_active(await_active);
    }

    /// Closes the channel.
    ///
    /// Returns `true` if this call closed the channel, and `false` if it was already closed.
    ///
    /// Receivers can still receive the messages that are left.
    ///
    /// See [`Receiver::close`] for examples.
    pub fn close(&self) -> bool {
        self.channel.close()
    }

    /// Whether the channel is closed.
    ///
    /// See [`Receiver::is_closed`] for examples.
    pub fn is_closed(&self) -> bool {
        lock(&self.channel.state).is_closed()
    }

    /// Whether the channel is empty.
    ///
    /// See [`Receiver::is_empty`] for examples.
    pub fn is_empty(&self) -> bool {
        lock(&self.channel.state).is_empty()
    }

    /// Whether the channel is full.
    ///
    /// See [`Receiver::is_full`] for examples.
    pub fn is_full(&self) -> bool {
        lock(&self.channel.state).is_full()
    }

    /// The number of messages in the channel.
    ///
    /// See [`Receiver::len`] for examples.
    pub fn len(&self) -> usize {
        lock(&self.channel.state).len()
    }

    /// The number of active receivers.
    ///
    /// Inactive receivers are not counted. Use [`InactiveReceiver::inactive_receiver_count`] for
    /// those.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(s.receiver_count(), 1);
    /// let r = r.deactivate();
    /// assert_eq!(s.receiver_count(), 0);
    ///
    /// let _r2 = r.activate_cloned();
    /// assert_eq!(r.receiver_count(), 1);
    /// assert_eq!(r.inactive_receiver_count(), 1);
    /// ```
    pub fn receiver_count(&self) -> usize {
        lock(&self.channel.state).receiver_count()
    }

    /// The number of inactive receivers for the channel.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    /// use zruntime::sync::broadcast::channel;
    ///
    /// let (s, r) = channel::<()>(NonZeroUsize::new(1).unwrap());
    /// assert_eq!(s.receiver_count(), 1);
    /// let r = r.deactivate();
    /// assert_eq!(s.receiver_count(), 0);
    ///
    /// let _r2 = r.activate_cloned();
    /// assert_eq!(r.receiver_count(), 1);
    /// assert_eq!(r.inactive_receiver_count(), 1);
    /// ```
    pub fn inactive_receiver_count(&self) -> usize {
        lock(&self.channel.state).inactive_receiver_count()
    }

    /// The number of senders for the channel.
    ///
    /// See [`Receiver::sender_count`] for examples.
    pub fn sender_count(&self) -> usize {
        lock(&self.channel.state).sender_count()
    }
}

impl<T> Clone for InactiveReceiver<T> {
    fn clone(&self) -> Self {
        lock(&self.channel.state).add_inactive_receiver();

        InactiveReceiver {
            channel: self.channel.clone(),
        }
    }
}

impl<T> Drop for InactiveReceiver<T> {
    fn drop(&mut self) {
        let notify = lock(&self.channel.state).remove_inactive_receiver();

        self.channel.notify(notify);
    }
}

/// The future returned by [`Sender::broadcast`].
#[derive(Debug)]
#[must_use = "futures do nothing unless .awaited"]
pub struct Send<'a, T> {
    sender: &'a Sender<T>,
    listener: Option<EventListener>,
    msg: Option<T>,
}

// The message is never pinned, so the future is `Unpin` whether the message is or not.
impl<T> Unpin for Send<'_, T> {}

impl<T: Clone> Future for Send<'_, T> {
    type Output = Result<Option<T>, SendError<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        loop {
            let msg = this.msg.take().unwrap();
            let channel = &this.sender.channel;

            // Attempt to send a message.
            match this.sender.try_broadcast(msg) {
                Ok(msg) => {
                    // A listener this future still holds may have been notified and not polled
                    // since. Let go of it first, which passes its notification on, so it cannot
                    // swallow the one below.
                    this.listener = None;

                    if !this.sender.is_full() {
                        // Not full still, so notify the next awaiting sender.
                        channel.send_ops.notify_unfenced(1);
                    }

                    return Poll::Ready(Ok(msg));
                }
                Err(TrySendError::Closed(msg)) => {
                    // Let go of a listener that may be notified, as on success.
                    this.listener = None;

                    return Poll::Ready(Err(SendError(msg)));
                }
                Err(TrySendError::Full(m)) => this.msg = Some(m),
                Err(TrySendError::Inactive(m)) if this.sender.await_active() => this.msg = Some(m),
                Err(TrySendError::Inactive(m)) => {
                    // Let go of a listener that may be notified, as on success: nothing may be
                    // there to wake the next waiting sender otherwise.
                    this.listener = None;

                    return Poll::Ready(Err(SendError(m)));
                }
            }

            // Sending failed - now start listening for notifications or wait for one.
            match &mut this.listener {
                None => {
                    // Start listening and then try sending again.
                    this.listener = Some(channel.send_ops.listen_unfenced());
                }
                Some(listener) => {
                    // Wait for a notification.
                    ready!(Pin::new(listener).poll(cx));
                    this.listener = None;
                }
            }
        }
    }
}

/// The future returned by [`Receiver::recv`].
#[derive(Debug)]
#[must_use = "futures do nothing unless .awaited"]
pub struct Recv<'a, T> {
    receiver: &'a mut Receiver<T>,
    listener: Option<EventListener>,
}

impl<T: Clone> Future for Recv<'_, T> {
    type Output = Result<T, RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        loop {
            // Attempt to receive a message.
            match this.receiver.try_recv() {
                Ok(msg) => return Poll::Ready(Ok(msg)),
                Err(TryRecvError::Closed) => return Poll::Ready(Err(RecvError::Closed)),
                Err(TryRecvError::Overflowed(n)) => {
                    return Poll::Ready(Err(RecvError::Overflowed(n)));
                }
                Err(TryRecvError::Empty) => {}
            }

            // Receiving failed - now start listening for notifications or wait for one.
            match &mut this.listener {
                None => {
                    // Start listening and then try receiving again.
                    this.listener = Some(this.receiver.channel.recv_ops.listen_unfenced());
                }
                Some(listener) => {
                    // Wait for a notification.
                    ready!(Pin::new(listener).poll(cx));
                    this.listener = None;
                }
            }
        }
    }
}

/// What the ends of a channel share: its state, behind a lock, and the two events that tell the
/// operations waiting on it that the state changed.
///
/// The documentation of the [`state`](crate::broadcast::state) module says what each change
/// notifies, and why the events are no part of the state, which here is also why they sit beside
/// the lock and not behind it. Run under the lock, a waker that panics would leave the operation
/// half done, with the poison-tolerant [`lock`] hiding it, and a waker that came back would
/// deadlock.
///
/// Listening takes no lock either. [`Event`] keeps a notification from slipping in between a
/// listener being taken and its caller checking what it waits for, as long as whoever notifies has
/// changed that before it notifies, which is the order every operation here keeps. And every
/// operation that waits listens first and checks after, as [`Event`] asks.
///
/// The channel listens and notifies without the event's fences, through `Event::listen_unfenced`
/// and `Event::notify_unfenced`. Every operation checks what it waits for under this lock, and
/// every one that changes it does so under this lock and notifies after: the lock then orders a
/// check after the change, or the listener taken before the check ahead of the notification.
#[derive(Debug)]
struct Channel<T> {
    state: Mutex<State<T>>,

    /// Send operations waiting while the channel is full, or has no active receiver.
    send_ops: Event,

    /// Receive operations waiting while the channel is empty and not closed.
    recv_ops: Event,
}

impl<T> Channel<T> {
    /// Makes a receiver that starts with no message available, and counts it as an active one.
    fn new_receiver(self: &Arc<Self>) -> Receiver<T> {
        let (pos, notify) = lock(&self.state).add_receiver();

        // Made before the notification and kept in a variable: if a waker panics in it, the
        // receiver is dropped as the panic unwinds, which counts it out again. Nothing is held
        // that its drop would need.
        let receiver = Receiver {
            channel: self.clone(),
            pos,
            listener: None,
        };

        self.notify(notify);

        receiver
    }

    /// Closes the channel, and tells the operations waiting on it.
    ///
    /// Returns `true` if this call has closed the channel and it was not closed already.
    fn close(&self) -> bool {
        let closed = lock(&self.state).close();

        if closed {
            self.notify(Some(Notify::Everyone));
        }

        closed
    }

    /// Sets the channel's capacity, and tells a waiting sender if that made room.
    fn set_capacity(&self, new_cap: NonZeroUsize) {
        // The messages that had to go are dropped last, once the senders are told.
        let (notify, _dropped) = lock(&self.state).set_capacity(new_cap);

        self.notify(notify);
    }

    /// Sets overflow mode, and tells the waiting senders if it was turned on.
    fn set_overflow(&self, overflow: bool) {
        let notify = lock(&self.state).set_overflow(overflow);

        self.notify(notify);
    }

    /// Sets whether senders wait for an active receiver, and tells the waiting senders if they no
    /// longer do.
    fn set_await_active(&self, await_active: bool) {
        let notify = lock(&self.state).set_await_active(await_active);

        self.notify(notify);
    }

    /// Notifies the operations waiting on the channel that a change to its state asks to notify.
    fn notify(&self, notify: Option<Notify>) {
        match notify {
            None => (),
            Some(Notify::OneSender) => {
                self.send_ops.notify_unfenced(1);
            }
            Some(Notify::Senders) => {
                self.send_ops.notify_unfenced(usize::MAX);
            }
            Some(Notify::Everyone) => {
                self.send_ops.notify_unfenced(usize::MAX);
                self.recv_ops.notify_unfenced(usize::MAX);
            }
        }
    }
}

/// The value behind a lock, taken whether or not a panic poisoned it.
///
/// The only code of anybody else that runs under it is that of a message that is cloned, or
/// formatted for the `Debug` of an end of the channel. It must not use the channel, and as long as
/// it does not, a panic in it leaves the state consistent, as the documentation of the
/// [`state`](crate::broadcast::state) module says.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
