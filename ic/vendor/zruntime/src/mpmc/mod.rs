//! An async multi-producer multi-consumer channel for the tasks of one thread, in which each
//! message goes to one receiver.
//!
//! [`bounded`] and [`unbounded`] create a channel and return its first [`Sender`] and
//! [`Receiver`]. Both can be cloned.
//!
//! A sender moves each message into the channel, and a receiver moves it out. Messages are never
//! cloned, so `T` need not be [`Clone`]. Messages are received in the order they were sent. Each
//! message goes to exactly one receiver.
//!
//! A bounded channel holds at most as many messages as its capacity. [`send`](Sender::send) waits
//! while the channel is full, and [`try_send`](Sender::try_send) fails. An unbounded channel holds
//! any number of messages, and sending to it never waits.
//!
//! A receiver receives through `&self`, so several tasks can share one receiver by reference and
//! each wait for the next message. A receiver is also a [`Stream`] of messages. The stream ends
//! when the channel is closed and empty.
//!
//! A channel is closed by [`Sender::close`], by [`Receiver::close`], when its last sender is
//! dropped, and when its last receiver is dropped. Sending to a closed channel fails and returns
//! the message. Receiving still returns the messages left in the channel, and fails only when none
//! is left. When the last receiver is dropped, the messages left in the channel are dropped at
//! once, because nothing can receive them.
//!
//! # One thread or several
//!
//! The ends of a channel stay on the thread that created it: they are neither
//! [`Send`](std::marker::Send) nor [`Sync`]. So the channel needs no lock and no atomic operation
//! of its own, and its messages can be of any type, such as an [`Rc`]. Use the channel of
//! [`sync::mpmc`](crate::sync::mpmc) to send messages from one thread to another. It has the same
//! API, and shares the error types with this one.
//!
//! The channel needs no runtime. It works under any executor that runs its tasks on the channel's
//! thread, and outside of a task as well.
//!
//! # Example
//!
//! Two senders and two receivers on a channel that holds two messages:
//!
//! ```
//! use std::num::NonZeroUsize;
//!
//! use futures::executor::block_on;
//! use zruntime::mpmc::{RecvError, TrySendError, bounded};
//!
//! block_on(async {
//!     let (s1, r1) = bounded(NonZeroUsize::new(2).unwrap());
//!     let s2 = s1.clone();
//!     let r2 = r1.clone();
//!
//!     // Two messages, from two different senders.
//!     s1.send("hello").await.unwrap();
//!     s2.send("world").await.unwrap();
//!
//!     // The channel is full, so `try_send` fails. A `send` would wait for room.
//!     assert_eq!(s1.try_send("again"), Err(TrySendError::Full("again")));
//!
//!     // Each message goes to one receiver, oldest first.
//!     assert_eq!(r1.recv().await, Ok("hello"));
//!     assert_eq!(r2.recv().await, Ok("world"));
//!     assert!(r1.try_recv().unwrap_err().is_empty());
//!
//!     // Dropping the last sender closes the channel. The receivers see that once there is no
//!     // message left in it.
//!     drop(s1);
//!     drop(s2);
//!     assert_eq!(r1.recv().await, Err(RecvError));
//!     assert_eq!(r2.recv().await, Err(RecvError));
//! });
//! ```
//!
//! # Spreading work over tasks
//!
//! Several tasks of a [`LocalRuntime`] can take jobs from one channel, so that a job that waits,
//! for I/O or a timer, does not hold up the others. The number of tasks limits how many jobs are
//! under way at once, and the capacity of the channel how many wait for a task:
//!
//! ```
//! # #[cfg(feature = "runtime")]
//! # {
//! use std::{num::NonZeroUsize, time::Duration};
//!
//! use zruntime::{LocalRuntime, mpmc};
//!
//! let runtime = LocalRuntime::new().unwrap();
//! let total = runtime.block_on(async {
//!     let (jobs, job_receiver) = mpmc::bounded::<u64>(NonZeroUsize::new(16).unwrap());
//!     let workers: Vec<_> = (0..4)
//!         .map(|_| {
//!             let jobs = job_receiver.clone();
//!             let runtime = runtime.clone();
//!
//!             zruntime::spawn_local(async move {
//!                 let mut sum = 0;
//!                 // The loop ends when the channel is closed and empty.
//!                 while let Ok(n) = jobs.recv().await {
//!                     // The other workers take the next jobs while this one waits.
//!                     runtime.sleep(Duration::from_micros(n)).await;
//!                     sum += n;
//!                 }
//!                 sum
//!             })
//!         })
//!         .collect();
//!
//!     for n in 1..=100 {
//!         jobs.send(n).await.unwrap();
//!     }
//!     // No more jobs. The workers' loops end after they take the last one.
//!     drop(jobs);
//!
//!     let mut total = 0;
//!     for worker in workers {
//!         total += worker.await.unwrap();
//!     }
//!     total
//! });
//!
//! assert_eq!(total, (1..=100).sum());
//! # }
//! ```
//!
//! These tasks all run on one core. The documentation of [`sync::mpmc`](crate::sync::mpmc) shows
//! how to spread work over several threads.
//!
//! # Giving up a wait
//!
//! It is safe to drop the future returned by [`Sender::send`] or [`Receiver::recv`] before it
//! completes. A timeout or a `select` can do this. A dropped [`Recv`] has taken no message. A
//! dropped [`Send`] has sent none, and its message is dropped with it. If a future was woken for a
//! message or for room and is then dropped, the wake-up passes to the next task waiting, so no
//! waiting task is left stranded.
//!
//! # Difference with `broadcast`
//!
//! The [`broadcast`] module has the same two sides, a sender and a receiver. It delivers every
//! message to every receiver, as a clone, so its messages must be [`Clone`]. This channel delivers
//! each message to one receiver only, and moves it there. Use `broadcast` when every receiver
//! must see every message, and this channel when receivers share the work.
//!
//! The `broadcast` module requires the `broadcast` feature.
//!
//! # Performance
//!
//! Benchmarks compared this channel with that of [`sync::mpmc`](crate::sync::mpmc), both used on
//! one thread, by the same code. The messages are `u64`s. The machine is a shared x86-64 one with
//! four cores. In the rows with tasks, each sender sends 10,000 messages, the tasks run on a
//! [`LocalRuntime`], and the row times all of the messages. The times are medians.
//!
//! | What is timed                                         | `mpmc` | `sync::mpmc` |
//! |-------------------------------------------------------|-------:|-------------:|
//! | A send and a receive, capacity 1                      |  19 ns |        50 ns |
//! | A send and a receive, unbounded                       |  17 ns |        50 ns |
//! | 1024 `try_send`s then 1024 `try_recv`s, capacity 1024 | 6.7 µs |        39 µs |
//! | 1024 `try_send`s then 1024 `try_recv`s, unbounded     | 6.5 µs |        39 µs |
//! | 4 sender tasks and 1 receiver task, capacity 16       | 1.6 ms |       4.0 ms |
//! | 4 sender and 4 receiver tasks, capacity 16            | 2.0 ms |       4.9 ms |
//!
//! The documentation of [`sync::mpmc`](crate::sync::mpmc) compares the channel of that module with
//! those of other crates. Its times on one thread are from another run, and so differ a little from
//! these. Its times of tasks are not comparable with these, because its tasks run on a tokio
//! runtime with four workers.
//!
//! [`Stream`]: futures_core::Stream
//! [`broadcast`]: https://docs.rs/zruntime/latest/zruntime/broadcast/index.html
//! [`LocalRuntime`]: https://docs.rs/zruntime/latest/zruntime/type.LocalRuntime.html

mod error;
pub(crate) mod state;

use std::{
    cell::RefCell,
    fmt,
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use futures_core::{
    ready,
    stream::{FusedStream, Stream},
};

pub use error::{RecvError, SendError, TryRecvError, TrySendError};
use state::State;

use crate::{
    event::{Event, EventListener},
    unwind::run_both,
};

/// Creates a channel that holds at most `cap` messages.
///
/// Returns the first sender and receiver. [`send`](Sender::send) waits while the channel is full,
/// and [`try_send`](Sender::try_send) fails.
///
/// The channel allocates room as messages arrive, not `cap` messages up front. A very large
/// capacity costs nothing until the messages are there.
///
/// # Example
///
/// ```
/// use std::num::NonZeroUsize;
///
/// use zruntime::mpmc::{TrySendError, bounded};
///
/// let (s, r) = bounded(NonZeroUsize::MIN);
///
/// s.try_send(1).unwrap();
/// // The channel holds one message at most.
/// assert_eq!(s.try_send(2), Err(TrySendError::Full(2)));
///
/// assert_eq!(r.try_recv(), Ok(1));
/// s.try_send(2).unwrap();
/// ```
pub fn bounded<T>(cap: NonZeroUsize) -> (Sender<T>, Receiver<T>) {
    channel(Some(cap))
}

/// Creates a channel that holds any number of messages.
///
/// Returns the first sender and receiver. Sending to the channel never waits for room.
///
/// # Example
///
/// ```
/// use zruntime::mpmc::unbounded;
///
/// let (s, r) = unbounded();
///
/// for i in 0..100 {
///     s.try_send(i).unwrap();
/// }
/// assert_eq!(s.len(), 100);
/// assert_eq!(r.try_recv(), Ok(0));
/// ```
pub fn unbounded<T>() -> (Sender<T>, Receiver<T>) {
    channel(None)
}

/// The sending side of a channel.
///
/// Senders can be cloned. When the last sender is dropped, the channel is closed. No more messages
/// can be sent, but the messages in the channel can still be received.
///
/// A sender stays on the thread that created the channel: it is neither
/// [`Send`](std::marker::Send) nor [`Sync`].
///
/// [`Sender::close`] also closes the channel.
pub struct Sender<T> {
    channel: Rc<Channel<T>>,
}

impl<T> Sender<T> {
    /// Sends `msg` into the channel.
    ///
    /// The returned future completes when the message is in the channel. If the channel is full,
    /// it waits for a receiver to make room. An unbounded channel is never full.
    ///
    /// # Errors
    ///
    /// Fails with a [`SendError`], which returns the message, if the channel is closed. This
    /// includes a channel that is closed while the future waits for room.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes is safe. Nothing is sent, and the message is
    /// dropped.
    ///
    /// # Example
    ///
    /// Sending to a full channel waits until a receive makes room:
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    ///
    /// use futures::{executor::block_on, future::join};
    /// use zruntime::mpmc::bounded;
    ///
    /// let (s, r) = bounded(NonZeroUsize::MIN);
    ///
    /// block_on(async {
    ///     s.send(1).await.unwrap();
    ///
    ///     let (sent, received) = join(s.send(2), r.recv()).await;
    ///     assert_eq!(sent, Ok(()));
    ///     assert_eq!(received, Ok(1));
    ///
    ///     assert_eq!(r.recv().await, Ok(2));
    /// });
    /// ```
    pub fn send(&self, msg: T) -> Send<'_, T> {
        Send {
            sender: self,
            listener: None,
            msg: Some(msg),
        }
    }

    /// Tries to send `msg` into the channel without waiting.
    ///
    /// # Errors
    ///
    /// Fails with [`TrySendError::Full`] if the channel is full. Fails with
    /// [`TrySendError::Closed`] if the channel is closed, even if it has room. Both errors return
    /// the message.
    ///
    /// # Example
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    ///
    /// use zruntime::mpmc::{TrySendError, bounded};
    ///
    /// let (s, r) = bounded(NonZeroUsize::MIN);
    ///
    /// assert_eq!(s.try_send(1), Ok(()));
    /// assert_eq!(s.try_send(2), Err(TrySendError::Full(2)));
    ///
    /// drop(r);
    /// assert_eq!(s.try_send(3), Err(TrySendError::Closed(3)));
    /// ```
    pub fn try_send(&self, msg: T) -> Result<(), TrySendError<T>> {
        self.channel.try_send(msg)
    }

    /// Closes the channel.
    ///
    /// Returns `true` if this call closed the channel, and `false` if it was already closed.
    ///
    /// Closing makes every send fail, including sends that are waiting for room. The messages in
    /// the channel can still be received. Once none is left, receives fail too, including receives
    /// that are waiting for a message.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::{TryRecvError, TrySendError, unbounded};
    ///
    /// let (s, r) = unbounded();
    /// s.try_send(1).unwrap();
    ///
    /// assert!(s.close());
    /// assert!(!s.close());
    /// assert_eq!(s.try_send(2), Err(TrySendError::Closed(2)));
    ///
    /// assert_eq!(r.try_recv(), Ok(1));
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Closed));
    /// ```
    pub fn close(&self) -> bool {
        self.channel.close()
    }

    /// Whether the channel is closed.
    ///
    /// A channel is closed by [`Sender::close`], by [`Receiver::close`], when its last sender is
    /// dropped, and when its last receiver is dropped. Receivers can still receive the messages
    /// that a closed channel holds.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (s, r) = unbounded::<()>();
    /// assert!(!s.is_closed());
    ///
    /// drop(r);
    /// assert!(s.is_closed());
    /// ```
    pub fn is_closed(&self) -> bool {
        self.channel.state.borrow().is_closed()
    }

    /// Whether the channel holds no messages.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (s, _r) = unbounded();
    /// assert!(s.is_empty());
    ///
    /// s.try_send(1).unwrap();
    /// assert!(!s.is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.channel.state.borrow().is_empty()
    }

    /// Whether the channel holds as many messages as its capacity.
    ///
    /// An unbounded channel is never full.
    ///
    /// # Example
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    ///
    /// use zruntime::mpmc::{bounded, unbounded};
    ///
    /// let (s, _r) = bounded(NonZeroUsize::MIN);
    /// assert!(!s.is_full());
    /// s.try_send(1).unwrap();
    /// assert!(s.is_full());
    ///
    /// let (s, _r) = unbounded();
    /// s.try_send(1).unwrap();
    /// assert!(!s.is_full());
    /// ```
    pub fn is_full(&self) -> bool {
        self.channel.state.borrow().is_full()
    }

    /// The number of messages in the channel.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (s, r) = unbounded();
    /// assert_eq!(s.len(), 0);
    ///
    /// s.try_send(1).unwrap();
    /// s.try_send(2).unwrap();
    /// assert_eq!(s.len(), 2);
    ///
    /// r.try_recv().unwrap();
    /// assert_eq!(s.len(), 1);
    /// ```
    pub fn len(&self) -> usize {
        self.channel.state.borrow().len()
    }

    /// The maximum number of messages the channel holds, or `None` if it is unbounded.
    ///
    /// # Example
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    ///
    /// use zruntime::mpmc::{bounded, unbounded};
    ///
    /// let (s, _r) = bounded::<()>(NonZeroUsize::new(5).unwrap());
    /// assert_eq!(s.capacity(), NonZeroUsize::new(5));
    ///
    /// let (s, _r) = unbounded::<()>();
    /// assert_eq!(s.capacity(), None);
    /// ```
    pub fn capacity(&self) -> Option<NonZeroUsize> {
        self.channel.state.borrow().capacity()
    }

    /// The number of senders of the channel.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (s1, _r) = unbounded::<()>();
    /// assert_eq!(s1.sender_count(), 1);
    ///
    /// let s2 = s1.clone();
    /// assert_eq!(s1.sender_count(), 2);
    ///
    /// drop(s2);
    /// assert_eq!(s1.sender_count(), 1);
    /// ```
    pub fn sender_count(&self) -> usize {
        self.channel.state.borrow().senders()
    }

    /// The number of receivers of the channel.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (s, r1) = unbounded::<()>();
    /// assert_eq!(s.receiver_count(), 1);
    ///
    /// let r2 = r1.clone();
    /// assert_eq!(s.receiver_count(), 2);
    ///
    /// drop((r1, r2));
    /// assert_eq!(s.receiver_count(), 0);
    /// ```
    pub fn receiver_count(&self) -> usize {
        self.channel.state.borrow().receivers()
    }
}

impl<T> Clone for Sender<T> {
    /// Creates another sender of the same channel.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::{TryRecvError, unbounded};
    ///
    /// let (s1, r) = unbounded();
    /// let s2 = s1.clone();
    ///
    /// // The channel stays open while at least one sender exists.
    /// drop(s1);
    /// s2.try_send(1).unwrap();
    /// assert_eq!(r.try_recv(), Ok(1));
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Empty));
    ///
    /// drop(s2);
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Closed));
    /// ```
    fn clone(&self) -> Self {
        self.channel.state.borrow_mut().add_sender();

        Sender {
            channel: self.channel.clone(),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let closed = self.channel.state.borrow_mut().remove_sender();

        if closed {
            self.channel.notify_closed();
        }
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.channel.fmt_end("Sender", f)
    }
}

/// The receiving side of a channel.
///
/// Receivers can be cloned. [`Receiver::recv`] takes `&self`, so a receiver can also be shared by
/// reference. Each message goes to one receiver. When the last receiver is dropped, the channel is
/// closed and the messages left in it are dropped, because nothing can receive them.
///
/// A receiver stays on the thread that created the channel: it is neither
/// [`Send`](std::marker::Send) nor [`Sync`].
///
/// [`Receiver::close`] also closes the channel.
///
/// A receiver is also a [`Stream`] of messages and a [`FusedStream`]. The stream ends when the
/// channel is closed and empty.
///
/// # Example
///
/// ```
/// use futures::{executor::block_on, stream::StreamExt};
/// use zruntime::mpmc::unbounded;
///
/// let (s, r) = unbounded();
/// s.try_send(1).unwrap();
/// s.try_send(2).unwrap();
/// drop(s);
///
/// assert_eq!(block_on(r.collect::<Vec<_>>()), [1, 2]);
/// ```
///
/// [`Stream`]: futures_core::Stream
/// [`FusedStream`]: futures_core::stream::FusedStream
pub struct Receiver<T> {
    channel: Rc<Channel<T>>,
    /// What the stream of this receiver waits on, kept from one poll of it to the next. A `recv`
    /// keeps its own listener in its future, so the two never share one.
    listener: Option<EventListener>,
}

impl<T> Receiver<T> {
    /// Receives the oldest message in the channel.
    ///
    /// The returned future completes with the message. If the channel has none, it waits for one
    /// to be sent.
    ///
    /// # Errors
    ///
    /// Fails with a [`RecvError`] if the channel is closed and has no message left. A closed
    /// channel still returns the messages it holds.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes is safe. It takes no message from the channel.
    ///
    /// # Example
    ///
    /// ```
    /// use futures::executor::block_on;
    /// use zruntime::mpmc::{RecvError, unbounded};
    ///
    /// let (s, r) = unbounded();
    /// s.try_send(1).unwrap();
    /// drop(s);
    ///
    /// block_on(async {
    ///     assert_eq!(r.recv().await, Ok(1));
    ///     // The channel is closed, and there is no message left in it.
    ///     assert_eq!(r.recv().await, Err(RecvError));
    /// });
    /// ```
    pub fn recv(&self) -> Recv<'_, T> {
        Recv {
            receiver: self,
            listener: None,
        }
    }

    /// Tries to receive the oldest message in the channel without waiting.
    ///
    /// # Errors
    ///
    /// Fails with [`TryRecvError::Empty`] if the channel has no message and is not closed. Fails
    /// with [`TryRecvError::Closed`] if it has no message and is closed. A closed channel still
    /// returns the messages left in it.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::{TryRecvError, unbounded};
    ///
    /// let (s, r) = unbounded();
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Empty));
    ///
    /// s.try_send(1).unwrap();
    /// assert_eq!(r.try_recv(), Ok(1));
    ///
    /// drop(s);
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Closed));
    /// ```
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.channel.try_recv()
    }

    /// Closes the channel.
    ///
    /// Returns `true` if this call closed the channel, and `false` if it was already closed.
    ///
    /// Closing makes every send fail, including sends that are waiting for room. The messages in
    /// the channel can still be received. Once none is left, receives fail too, including receives
    /// that are waiting for a message.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::{TryRecvError, TrySendError, unbounded};
    ///
    /// let (s, r) = unbounded();
    /// s.try_send(1).unwrap();
    ///
    /// assert!(r.close());
    /// assert!(!r.close());
    /// assert_eq!(s.try_send(2), Err(TrySendError::Closed(2)));
    ///
    /// assert_eq!(r.try_recv(), Ok(1));
    /// assert_eq!(r.try_recv(), Err(TryRecvError::Closed));
    /// ```
    pub fn close(&self) -> bool {
        self.channel.close()
    }

    /// Whether the channel is closed.
    ///
    /// See [`Sender::is_closed`] for what closes a channel.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (s, r) = unbounded::<()>();
    /// assert!(!r.is_closed());
    ///
    /// drop(s);
    /// assert!(r.is_closed());
    /// ```
    pub fn is_closed(&self) -> bool {
        self.channel.state.borrow().is_closed()
    }

    /// Whether the channel holds no messages.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (s, r) = unbounded();
    /// assert!(r.is_empty());
    ///
    /// s.try_send(1).unwrap();
    /// assert!(!r.is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.channel.state.borrow().is_empty()
    }

    /// Whether the channel holds as many messages as its capacity.
    ///
    /// An unbounded channel is never full.
    ///
    /// # Example
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    ///
    /// use zruntime::mpmc::bounded;
    ///
    /// let (s, r) = bounded(NonZeroUsize::MIN);
    /// assert!(!r.is_full());
    ///
    /// s.try_send(1).unwrap();
    /// assert!(r.is_full());
    /// ```
    pub fn is_full(&self) -> bool {
        self.channel.state.borrow().is_full()
    }

    /// The number of messages in the channel.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (s, r) = unbounded();
    /// s.try_send(1).unwrap();
    /// s.try_send(2).unwrap();
    /// assert_eq!(r.len(), 2);
    ///
    /// r.try_recv().unwrap();
    /// assert_eq!(r.len(), 1);
    /// ```
    pub fn len(&self) -> usize {
        self.channel.state.borrow().len()
    }

    /// The maximum number of messages the channel holds, or `None` if it is unbounded.
    ///
    /// # Example
    ///
    /// ```
    /// use std::num::NonZeroUsize;
    ///
    /// use zruntime::mpmc::{bounded, unbounded};
    ///
    /// let (_s, r) = bounded::<()>(NonZeroUsize::new(5).unwrap());
    /// assert_eq!(r.capacity(), NonZeroUsize::new(5));
    ///
    /// let (_s, r) = unbounded::<()>();
    /// assert_eq!(r.capacity(), None);
    /// ```
    pub fn capacity(&self) -> Option<NonZeroUsize> {
        self.channel.state.borrow().capacity()
    }

    /// The number of senders of the channel.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (s1, r) = unbounded::<()>();
    /// let s2 = s1.clone();
    /// assert_eq!(r.sender_count(), 2);
    ///
    /// drop((s1, s2));
    /// assert_eq!(r.sender_count(), 0);
    /// ```
    pub fn sender_count(&self) -> usize {
        self.channel.state.borrow().senders()
    }

    /// The number of receivers of the channel.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::unbounded;
    ///
    /// let (_s, r1) = unbounded::<()>();
    /// assert_eq!(r1.receiver_count(), 1);
    ///
    /// let r2 = r1.clone();
    /// assert_eq!(r1.receiver_count(), 2);
    ///
    /// drop(r2);
    /// assert_eq!(r1.receiver_count(), 1);
    /// ```
    pub fn receiver_count(&self) -> usize {
        self.channel.state.borrow().receivers()
    }
}

impl<T> Clone for Receiver<T> {
    /// Creates another receiver of the same channel.
    ///
    /// The receivers share the messages in the channel. A message is not copied: it goes to one
    /// receiver.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::mpmc::{TryRecvError, unbounded};
    ///
    /// let (s, r1) = unbounded();
    /// let r2 = r1.clone();
    /// s.try_send(1).unwrap();
    ///
    /// // The message goes to whichever receiver asks first, and to no other.
    /// assert_eq!(r2.try_recv(), Ok(1));
    /// assert_eq!(r1.try_recv(), Err(TryRecvError::Empty));
    /// ```
    fn clone(&self) -> Self {
        self.channel.state.borrow_mut().add_receiver();

        Receiver {
            channel: self.channel.clone(),
            listener: None,
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        // The receiver is counted out, and the channel closed if it was the last, before any of
        // somebody else's code runs below: the waker the stream's listener holds, the wakers of
        // the operations waiting, and the `Drop` of the messages left. Each may panic, and none is
        // to leave the channel counting a receiver that is gone.
        let (closed, left) = self.channel.state.borrow_mut().remove_receiver();

        let listener = self.listener.take();
        run_both(
            // Let go of the stream's listener first: closing the channel would notify it, and
            // wake the task that last polled the stream, for a receiver that is gone.
            || drop(listener),
            || {
                run_both(
                    || {
                        if closed {
                            self.channel.notify_closed();
                        }
                    },
                    // The messages left go last, once every operation waiting has been told.
                    || drop(left),
                )
            },
        );
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.channel.fmt_end("Receiver", f)
    }
}

impl<T> Stream for Receiver<T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let this = self.get_mut();

        loop {
            // A listener this stream holds is polled before anything else, as `Recv::poll` does.
            if let Some(listener) = &mut this.listener {
                ready!(Pin::new(listener).poll(cx));
                this.listener = None;
            }

            match this.channel.try_recv() {
                Ok(msg) => return Poll::Ready(Some(msg)),
                Err(TryRecvError::Closed) => return Poll::Ready(None),
                // Nothing to receive yet: wait on a listener, as `Recv::poll` does.
                Err(TryRecvError::Empty) => {
                    this.listener = Some(this.channel.stream_ops.listen());
                }
            }
        }
    }
}

impl<T> FusedStream for Receiver<T> {
    fn is_terminated(&self) -> bool {
        self.channel.state.borrow().is_drained()
    }
}

/// The future returned by [`Sender::send`].
///
/// It completes with `Ok(())` when the message is in the channel. If the channel is closed, it
/// completes with a [`SendError`] that returns the message.
///
/// # Panics
///
/// Panics if it is polled again after it completed, because the message is gone by then.
#[must_use = "futures do nothing unless .awaited"]
pub struct Send<'a, T> {
    sender: &'a Sender<T>,
    /// What this future waits on while the channel is full.
    listener: Option<EventListener>,
    /// The message, until it is in the channel or handed back.
    msg: Option<T>,
}

// The message is never pinned, so the future is `Unpin` whether the message is or not.
impl<T> Unpin for Send<'_, T> {}

impl<T> Future for Send<'_, T> {
    type Output = Result<(), SendError<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        loop {
            // A listener this future holds is polled before anything else. One that completes has
            // taken its notification. One dropped while notified, as it would be by a try that
            // succeeds, passes it on to the next operation waiting, which would be woken for
            // nothing at every ordinary wakeup.
            if let Some(listener) = &mut this.listener {
                ready!(Pin::new(listener).poll(cx));
                this.listener = None;
            }

            let msg = this
                .msg
                .take()
                .expect("a `Send` is not polled again once it completed: its message is gone");
            match this.sender.try_send(msg) {
                Ok(()) => return Poll::Ready(Ok(())),
                Err(TrySendError::Closed(msg)) => return Poll::Ready(Err(SendError(msg))),
                // No room yet: wait on a listener for some. Nothing else runs on this thread
                // between the try and the listening, so no room made can go unheard.
                Err(TrySendError::Full(msg)) => {
                    this.msg = Some(msg);
                    this.listener = Some(this.sender.channel.send_ops.listen());
                }
            }
        }
    }
}

impl<T> fmt::Debug for Send<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The message is left out: `T` need not be `Debug`.
        f.debug_struct("Send")
            .field("sender", self.sender)
            .field("waiting", &self.listener.is_some())
            .finish_non_exhaustive()
    }
}

/// The future returned by [`Receiver::recv`].
///
/// It completes with the message, or with a [`RecvError`] if the channel is closed and has no
/// message left.
#[must_use = "futures do nothing unless .awaited"]
pub struct Recv<'a, T> {
    receiver: &'a Receiver<T>,
    /// What this future waits on while the channel has no message.
    listener: Option<EventListener>,
}

impl<T> Future for Recv<'_, T> {
    type Output = Result<T, RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        loop {
            // A listener this future holds is polled before anything else, as `Send::poll` does.
            if let Some(listener) = &mut this.listener {
                ready!(Pin::new(listener).poll(cx));
                this.listener = None;
            }

            match this.receiver.try_recv() {
                Ok(msg) => return Poll::Ready(Ok(msg)),
                Err(TryRecvError::Closed) => return Poll::Ready(Err(RecvError)),
                // Nothing to receive yet: wait on a listener for a message, which can't go unheard
                // either.
                Err(TryRecvError::Empty) => {
                    this.listener = Some(this.receiver.channel.recv_ops.listen());
                }
            }
        }
    }
}

impl<T> fmt::Debug for Recv<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recv")
            .field("receiver", self.receiver)
            .field("waiting", &self.listener.is_some())
            .finish_non_exhaustive()
    }
}

/// Makes a channel with room for `capacity` messages, or for any number if it is `None`, and its
/// first sender and receiver.
fn channel<T>(capacity: Option<NonZeroUsize>) -> (Sender<T>, Receiver<T>) {
    let channel = Rc::new(Channel {
        state: RefCell::new(State::new(capacity)),
        send_ops: Event::new(),
        recv_ops: Event::new(),
        stream_ops: Event::new(),
    });

    let sender = Sender {
        channel: channel.clone(),
    };
    let receiver = Receiver {
        channel,
        listener: None,
    };

    (sender, receiver)
}

/// What the ends of a channel share: its state, and the three events that tell the operations
/// waiting on it that the state changed.
///
/// The documentation of the [`state`] module says what each change notifies, and why the events
/// are no part of the state. An operation notifies them, and drops whatever left the channel, only
/// once it no longer borrows the state. So nothing but the code of that module runs while the
/// state is borrowed, and no borrow ever finds it borrowed already: a message is moved, never
/// cloned, and the wakers of the operations waiting are woken, cloned and dropped by [`Event`].
struct Channel<T> {
    state: RefCell<State<T>>,
    /// Send operations waiting for room, in a bounded channel.
    send_ops: Event,
    /// [`Recv`] operations waiting for a message.
    recv_ops: Event,
    /// Receivers polled as streams, waiting for a message.
    stream_ops: Event,
}

impl<T> Channel<T> {
    /// Puts `msg` in the channel if it is open and has room, and tells the receivers waiting for a
    /// message if it did. Otherwise hands `msg` back, in the error.
    fn try_send(&self, msg: T) -> Result<(), TrySendError<T>> {
        self.state.borrow_mut().push(msg)?;

        // Both, even if a waker panics on the first: a stream left unwoken would wait with the
        // message in the channel.
        run_both(
            || {
                self.recv_ops.notify_additional(1);
            },
            || {
                self.stream_ops.notify(usize::MAX);
            },
        );

        Ok(())
    }

    /// Takes the oldest message out of the channel, if there is one, and tells a sender waiting for
    /// room if that made some.
    fn try_recv(&self) -> Result<T, TryRecvError> {
        let (msg, bounded) = {
            let mut state = self.state.borrow_mut();

            (state.pop()?, state.capacity().is_some())
        };

        if bounded {
            self.send_ops.notify_additional(1);
        }

        Ok(msg)
    }

    /// Closes the channel, and tells the operations waiting on it.
    ///
    /// Returns `true` if this call closed the channel, and `false` if it was closed already.
    fn close(&self) -> bool {
        let closed = self.state.borrow_mut().close();

        if closed {
            self.notify_closed();
        }

        closed
    }

    /// Notifies every operation waiting on the channel that it is closed, on all three events
    /// even if a waker panics on one of them.
    fn notify_closed(&self) {
        run_both(
            || {
                self.send_ops.notify(usize::MAX);
            },
            || {
                run_both(
                    || {
                        self.recv_ops.notify(usize::MAX);
                    },
                    || {
                        self.stream_ops.notify(usize::MAX);
                    },
                )
            },
        );
    }

    /// Writes what an end of the channel, named `end`, says of the channel for its `Debug`.
    fn fmt_end(&self, end: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let summary = self.state.borrow().summary();

        summary.fmt_end(end, f)
    }
}
