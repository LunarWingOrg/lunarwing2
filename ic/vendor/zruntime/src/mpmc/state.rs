//! What the ends of a channel share, whether they are on one thread or on several, and what each
//! change to it has the channel notify.
//!
//! A channel keeps its [`State`] beside three events, on which the operations waiting on it listen.
//! The events are not part of the state, because an operation notifies them only once it has let go
//! of the state. A notification wakes tasks, and waking one runs its waker, which is somebody
//! else's code: it may panic, and it may come straight back to the channel. So each operation
//! changes the state and decides what to notify, lets go of the state, notifies, and only then
//! drops any message that left the channel, which is somebody else's code too.
//!
//! A panic in any of that leaves the rest of it done. The state is settled before it is let go of,
//! so a sender or receiver dropped is counted out, and the channel closed, whatever panics after.
//! And every notification is sent, and every message and listener dropped, even where one before it
//! panics, through [`run_both`](crate::unwind::run_both): a waker that panics on one event does not
//! leave an operation waiting on another for good.
//!
//! What a change notifies, and how:
//!
//! * A message sent is one more for a receiver to take. It notifies `recv_ops` with
//!   `notify_additional(1)`, which reaches one more waiting `Recv`. The counting `notify(1)` would
//!   not do: it reaches nobody where a `Recv` was notified already and has not been polled yet, and
//!   that `Recv` takes one message at most, so another one would go on waiting with a message in
//!   the channel. It notifies `stream_ops` as well, in full, for the reason below.
//! * A message received from a bounded channel is room for one more message. It notifies `send_ops`
//!   with `notify_additional(1)`, for the same reason: one more waiting `Send`, and whether or not
//!   an earlier one is notified already. An unbounded channel has no sender waiting for room, so a
//!   receive from it notifies nobody.
//! * A channel closed is news for every operation waiting on it, which are all notified, in full,
//!   on all three events. Only the call that closed it notifies: an operation that comes after that
//!   finds the channel closed, and does not wait.
//!
//! A receiver's stream waits on `stream_ops`, and not on `recv_ops` as a `Recv` does, and every
//! send notifies every stream waiting there. A stream keeps its listener in the `Receiver`, from
//! one poll to the next, and so beyond the life of any one `next()` future that polled it. One that
//! is notified and then not polled again, because its `next()` lost a `select!` or its task is busy
//! elsewhere, keeps that notification until it is. Had it waited on `recv_ops`, the notification
//! could be the one a waiting `Recv` needed for the message sent, which would then wait with the
//! message in the channel, possibly for good. With the streams on an event of their own, and all of
//! them notified by every send, a stream never holds a notification anybody else needs: each one is
//! woken for each message, the one that polls first gets it, and the others find the channel empty
//! again and wait for the next.
//!
//! A `Send` or a `Recv` that completes, either way, holds no listener as it returns, so a future
//! kept after that holds no notification. One dropped before it completes passes on the
//! notification its listener holds, as an event has a listener dropped while notified do, which is
//! what a cancelled operation is to do. And one that has waited polls its listener before it tries
//! again, and not after: a listener that completes has taken its notification, where one dropped as
//! the try succeeds would pass it on to the next operation waiting, for a wakeup it has no use for.
//!
//! A listener that an operation has only just taken is another matter. In `sync::mpmc`, the
//! operation tries once more before it waits on that listener, as another thread may have changed
//! the channel in between, and lets go of it if the try succeeds. That passes on a notification
//! that has reached it by then, which the operation did not need.

use std::{collections::VecDeque, fmt, mem, num::NonZeroUsize};

use super::{TryRecvError, TrySendError};

/// The messages of a channel, and who is there to send and to receive them.
///
/// `queue` comes first, whatever order the compiler would choose, for the channel of several
/// threads to have the queue's head and length share a cache line with the word of the lock that it
/// keeps this behind.
#[repr(C)]
pub(crate) struct State<T> {
    /// The messages in the channel, the oldest first.
    queue: VecDeque<T>,
    /// How many messages the channel holds at most, or `None` for any number.
    capacity: Option<NonZeroUsize>,
    /// How many senders there are.
    senders: usize,
    /// How many receivers there are.
    receivers: usize,
    /// Whether the channel is closed.
    closed: bool,
}

#[cfg(test)]
const _: () = assert!(mem::offset_of!(State<u64>, queue) == 0);

impl<T> State<T> {
    /// An open channel with room for `capacity` messages, or for any number if it is `None`, and
    /// with one sender and one receiver.
    pub(crate) fn new(capacity: Option<NonZeroUsize>) -> Self {
        Self {
            // Empty and unallocated, whatever the capacity. It says how many messages the queue may
            // hold, not how much room to get for them up front, which would fail for a capacity
            // as large as `NonZeroUsize::MAX`.
            queue: VecDeque::new(),
            capacity,
            senders: 1,
            receivers: 1,
            closed: false,
        }
    }

    /// Puts `msg` in the channel if it is open and has room. Otherwise hands `msg` back, in the
    /// error.
    pub(crate) fn push(&mut self, msg: T) -> Result<(), TrySendError<T>> {
        if self.closed {
            return Err(TrySendError::Closed(msg));
        }
        if self.is_full() {
            return Err(TrySendError::Full(msg));
        }

        self.queue.push_back(msg);

        Ok(())
    }

    /// Takes the oldest message out of the channel, if there is one.
    pub(crate) fn pop(&mut self) -> Result<T, TryRecvError> {
        match self.queue.pop_front() {
            Some(msg) => Ok(msg),
            None if self.closed => Err(TryRecvError::Closed),
            None => Err(TryRecvError::Empty),
        }
    }

    /// Closes the channel, and tells whether this call did, and not an earlier one.
    ///
    /// The caller that closed it is to notify every waiting operation once it has let go of the
    /// state.
    pub(crate) fn close(&mut self) -> bool {
        !mem::replace(&mut self.closed, true)
    }

    /// Counts one more sender.
    pub(crate) fn add_sender(&mut self) {
        self.senders += 1;
    }

    /// Counts a sender out, and closes the channel if it was the last one. Tells whether it closed
    /// it, as [`State::close`] does.
    pub(crate) fn remove_sender(&mut self) -> bool {
        self.senders -= 1;

        self.senders == 0 && self.close()
    }

    /// Counts one more receiver.
    pub(crate) fn add_receiver(&mut self) {
        self.receivers += 1;
    }

    /// Counts a receiver out. The last one closes the channel, and leaves the messages in it to
    /// nobody: nothing can receive them any more, as no sender can make a receiver.
    ///
    /// Tells whether it closed the channel, as [`State::close`] does, and hands back the messages
    /// left, which the caller is to drop once it has let go of the state.
    pub(crate) fn remove_receiver(&mut self) -> (bool, VecDeque<T>) {
        self.receivers -= 1;
        if self.receivers > 0 {
            return (false, VecDeque::new());
        }

        (self.close(), mem::take(&mut self.queue))
    }

    /// Whether the channel is closed.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    /// Whether the channel is closed and has no message left.
    pub(crate) fn is_drained(&self) -> bool {
        self.closed && self.queue.is_empty()
    }

    /// Whether the channel holds no messages.
    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Whether the channel holds as many messages as it may.
    pub(crate) fn is_full(&self) -> bool {
        self.capacity
            .is_some_and(|capacity| self.queue.len() >= capacity.get())
    }

    /// How many messages the channel holds.
    pub(crate) fn len(&self) -> usize {
        self.queue.len()
    }

    /// How many messages the channel holds at most, or `None` for any number.
    pub(crate) fn capacity(&self) -> Option<NonZeroUsize> {
        self.capacity
    }

    /// How many senders there are.
    pub(crate) fn senders(&self) -> usize {
        self.senders
    }

    /// How many receivers there are.
    pub(crate) fn receivers(&self) -> usize {
        self.receivers
    }

    /// What there is to say of the channel in the `Debug` of its ends.
    pub(crate) fn summary(&self) -> Summary {
        Summary {
            len: self.queue.len(),
            capacity: self.capacity,
            senders: self.senders,
            receivers: self.receivers,
            closed: self.closed,
        }
    }
}

/// The numbers of a channel, copied out of its [`State`] so that they are written with the state
/// let go of: a `Formatter` is somebody else's code, which may panic, and may come back to the
/// channel.
pub(crate) struct Summary {
    len: usize,
    capacity: Option<NonZeroUsize>,
    senders: usize,
    receivers: usize,
    closed: bool,
}

impl Summary {
    /// Writes what an end of the channel, named `end`, says of the channel for its `Debug`.
    pub(crate) fn fmt_end(&self, end: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(end)
            .field("len", &self.len)
            .field("capacity", &self.capacity)
            .field("senders", &self.senders)
            .field("receivers", &self.receivers)
            .field("closed", &self.closed)
            .finish()
    }
}
