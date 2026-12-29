// Moved from the async-broadcast crate; see `LICENSE` for its copyright notices.

//! What the ends of a channel share, whether they are on one thread or on several, and who is to
//! hear of each change to it.
//!
//! A channel keeps its [`State`] beside two events, on which the operations waiting on it listen:
//! `send_ops` for the senders waiting for room or for an active receiver, and `recv_ops` for the
//! receivers waiting for a message. The events are not part of the state, because an operation
//! notifies them only once it has let go of the state. A notification wakes tasks, and waking one
//! runs its waker, which is somebody else's code: it may panic, and it may come straight back to
//! the channel. So each operation changes the state, is told what to [`Notify`], if anything, lets
//! go of the state, notifies, and only then drops any messages that left the channel, which is
//! somebody else's code too.
//!
//! Only two pieces of somebody else's code run while the state is held. One is `T::clone`, in
//! [`State::recv`], for a message that other receivers have yet to get. A panic in it leaves the
//! state consistent. The receiver's position and the message's count of receivers are updated
//! before the clone, which changes nothing else, so the panic costs this receiver the message and
//! no more. Nobody is left to notify either: a message is cloned only where it stays in the
//! channel, and it is the one that leaves that makes room. The other is `T::fmt`, for the `Debug`
//! of an end of the channel, which changes nothing.
//!
//! Neither of them may use the channel, as the state is held already: that deadlocks or panics. To
//! drop an end of the channel is to use it too. Where that panics, the end is gone but still
//! counted, so the state is not consistent after it, and where it panics as another panic unwinds,
//! the process aborts.

use std::{collections::VecDeque, mem, num::NonZeroUsize};

use super::{TryRecvError, TrySendError};

/// The messages of a channel, who is there to send and to receive them, and how it is set up.
#[derive(Debug)]
pub(crate) struct State<T> {
    /// The messages in the channel, the oldest first, each with the number of receivers that have
    /// yet to get it.
    queue: VecDeque<(T, usize)>,
    /// How many messages the channel holds at most, which the capacity of `queue` may be above.
    capacity: NonZeroUsize,
    /// How many active receivers there are.
    receiver_count: usize,
    inactive_receiver_count: usize,
    sender_count: usize,
    /// Send sequence number of the front of the queue.
    head_pos: u64,
    /// Whether a message sent to a full channel takes the place of the oldest one.
    overflow: bool,
    /// Whether senders wait for an active receiver where there is none.
    await_active: bool,
    is_closed: bool,
}

impl<T> State<T> {
    /// An open channel with room for `capacity` messages, with one sender and one active receiver.
    pub(crate) fn new(capacity: NonZeroUsize) -> Self {
        Self {
            queue: VecDeque::with_capacity(capacity.get()),
            capacity,
            receiver_count: 1,
            inactive_receiver_count: 0,
            sender_count: 1,
            head_pos: 0,
            overflow: false,
            await_active: true,
            is_closed: false,
        }
    }

    /// Puts `msg` in the channel, for every active receiver to get, or hands it back in the error.
    ///
    /// Returns the oldest message where it had to make room, in overflow mode. The caller is to
    /// notify every receiver waiting, as each of them gets the message.
    pub(crate) fn send(&mut self, msg: T) -> Result<Option<T>, TrySendError<T>> {
        if self.is_closed {
            return Err(TrySendError::Closed(msg));
        }
        if self.receiver_count == 0 {
            assert!(self.inactive_receiver_count != 0);

            return Err(TrySendError::Inactive(msg));
        }

        let removed = if !self.is_full() {
            None
        } else if self.overflow {
            self.head_pos += 1;

            self.queue.pop_front().map(|(msg, _)| msg)
        } else {
            return Err(TrySendError::Full(msg));
        };
        self.queue.push_back((msg, self.receiver_count));

        Ok(removed)
    }

    /// The message at `pos`, for the receiver that got to there, which moves on past it.
    ///
    /// The last receiver to want the message takes it out of the channel, and the others clone it.
    pub(crate) fn recv(&mut self, pos: &mut u64) -> Result<(T, Option<Notify>), TryRecvError>
    where
        T: Clone,
    {
        let room = self.room();

        Ok(match self.take(pos)? {
            Ok(msg) => (msg, room),
            Err(msg) => (msg.clone(), None),
        })
    }

    /// Closes the channel.
    ///
    /// Returns `true` if this call closed the channel, and `false` if it was closed already. The
    /// caller that closed it is to notify [`Notify::Everyone`].
    pub(crate) fn close(&mut self) -> bool {
        !mem::replace(&mut self.is_closed, true)
    }

    /// Counts a new sender.
    pub(crate) fn add_sender(&mut self) {
        self.sender_count += 1;
    }

    /// Counts a sender out, and closes the channel if it was the last.
    pub(crate) fn remove_sender(&mut self) -> Option<Notify> {
        self.sender_count -= 1;

        (self.sender_count == 0 && self.close()).then_some(Notify::Everyone)
    }

    /// Counts a new active receiver, which is to get the messages sent from now on.
    ///
    /// Returns the position it starts from.
    pub(crate) fn add_receiver(&mut self) -> (u64, Option<Notify>) {
        self.receiver_count += 1;

        // The channel may have had no active receiver until now, only inactive ones keeping it
        // open, and senders may be waiting for exactly that.
        let notify = if self.receiver_count > 1 {
            None
        } else if self.overflow {
            // All of them can send now, but one that fills the channel would pass nothing on.
            Some(Notify::Senders)
        } else {
            Some(Notify::OneSender)
        };

        (self.tail_pos(), notify)
    }

    /// Counts a new active receiver, which is to get the messages from `pos` on, as the active
    /// receiver that it is a clone of.
    pub(crate) fn add_receiver_at(&mut self, pos: u64) {
        self.receiver_count += 1;

        // One more to wait for, for each message that the receiver cloned has yet to get.
        let received = pos.saturating_sub(self.head_pos) as usize;
        for (_, waiters) in self.queue.iter_mut().skip(received) {
            *waiters += 1;
        }
    }

    /// Counts an active receiver that got to `pos` out, and closes the channel if it was the last
    /// one, active or not.
    ///
    /// Returns the messages that it was the last to want, for the caller to drop once it has let
    /// go of the state and notified: a message's `Drop` is somebody else's code.
    pub(crate) fn remove_receiver(&mut self, mut pos: u64) -> (Option<Notify>, Vec<T>) {
        let mut last = Vec::new();
        loop {
            match self.take(&mut pos) {
                Ok(Ok(msg)) => last.push(msg),
                Ok(Err(_)) | Err(TryRecvError::Overflowed(_)) => continue,
                Err(TryRecvError::Closed | TryRecvError::Empty) => break,
            }
        }

        self.receiver_count -= 1;

        let notify = if self.close_unreceivable() {
            Some(Notify::Everyone)
        } else if !self.is_closed && self.receiver_count == 0 && !self.await_active {
            // Only inactive receivers are left, and a sender is not to wait for an active one: one
            // that waits for room would wait for good. Every waiting sender is to find out, and
            // each one that does not send passes nothing on.
            Some(Notify::Senders)
        } else if !last.is_empty() {
            self.room()
        } else {
            None
        };

        (notify, last)
    }

    /// Counts a new inactive receiver.
    pub(crate) fn add_inactive_receiver(&mut self) {
        self.inactive_receiver_count += 1;
    }

    /// Counts an inactive receiver out, and closes the channel if it was the last one, active or
    /// not.
    pub(crate) fn remove_inactive_receiver(&mut self) -> Option<Notify> {
        self.inactive_receiver_count -= 1;

        self.close_unreceivable().then_some(Notify::Everyone)
    }

    /// Sets how many messages the channel holds at most.
    ///
    /// Returns the messages that had to go because the channel now holds fewer, the oldest ones,
    /// for the caller to drop once it has let go of the state and notified: a message's `Drop` is
    /// somebody else's code.
    pub(crate) fn set_capacity(&mut self, capacity: NonZeroUsize) -> (Option<Notify>, Vec<T>) {
        let grown = capacity > mem::replace(&mut self.capacity, capacity);

        let capacity = capacity.get();
        if capacity > self.queue.capacity() {
            let diff = capacity - self.queue.capacity();
            self.queue.reserve(diff);
        }

        let excess = self.queue.len().saturating_sub(capacity);
        self.head_pos += excess as u64;
        let dropped = self.queue.drain(..excess).map(|(msg, _)| msg).collect();

        (grown.then_some(Notify::OneSender), dropped)
    }

    /// Turns overflow mode on or off.
    pub(crate) fn set_overflow(&mut self, overflow: bool) -> Option<Notify> {
        let was = mem::replace(&mut self.overflow, overflow);

        // A full queue stays full in overflow mode, so a sender that goes through passes nothing
        // on: every waiting sender is to hear of it.
        (overflow && !was).then_some(Notify::Senders)
    }

    /// Sets whether senders wait for an active receiver where there is none.
    pub(crate) fn set_await_active(&mut self, await_active: bool) -> Option<Notify> {
        let was = mem::replace(&mut self.await_active, await_active);

        // The senders waiting for an active receiver are to give up, each with an error.
        (was && !await_active).then_some(Notify::Senders)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.is_closed
    }

    /// Whether the channel is closed, with no message left for a receiver that got to `pos`.
    ///
    /// The other receivers may still have messages to get. The messages that this one missed are
    /// no longer there for it.
    pub(crate) fn is_drained_at(&self, pos: u64) -> bool {
        self.is_closed && pos.max(self.head_pos) == self.tail_pos()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub(crate) fn is_full(&self) -> bool {
        self.queue.len() == self.capacity.get()
    }

    pub(crate) fn len(&self) -> usize {
        self.queue.len()
    }

    pub(crate) fn capacity(&self) -> NonZeroUsize {
        self.capacity
    }

    pub(crate) fn overflow(&self) -> bool {
        self.overflow
    }

    pub(crate) fn await_active(&self) -> bool {
        self.await_active
    }

    /// The number of active receivers.
    pub(crate) fn receiver_count(&self) -> usize {
        self.receiver_count
    }

    pub(crate) fn inactive_receiver_count(&self) -> usize {
        self.inactive_receiver_count
    }

    pub(crate) fn sender_count(&self) -> usize {
        self.sender_count
    }

    /// The message at `pos`, for the receiver that got to there, which moves on past it.
    ///
    /// The message is popped off the front of the queue if this receiver was the last to want it,
    /// which makes room. Otherwise it stays, and this returns a reference to it.
    fn take(&mut self, pos: &mut u64) -> Result<Result<T, &T>, TryRecvError> {
        let Some(i) = pos.checked_sub(self.head_pos) else {
            let missed = self.head_pos - *pos;
            *pos = self.head_pos;

            return Err(TryRecvError::Overflowed(missed));
        };
        let i = i
            .try_into()
            .expect("Head position more than usize::MAX behind a receiver");

        let Some((_, waiters)) = self.queue.get_mut(i) else {
            debug_assert_eq!(i, self.queue.len());

            return Err(if self.is_closed {
                TryRecvError::Closed
            } else {
                TryRecvError::Empty
            });
        };
        *pos += 1;
        *waiters -= 1;
        if *waiters != 0 {
            return Ok(Err(&self.queue[i].0));
        }

        // Only the first message of the queue can have nobody left to wait for.
        assert_eq!(i, 0);
        let (msg, _) = self.queue.pop_front().unwrap();
        self.head_pos += 1;

        Ok(Ok(msg))
    }

    /// Who to notify of a message that left the channel: a sender waiting for the room it made.
    ///
    /// In overflow mode, no sender waits for room.
    fn room(&self) -> Option<Notify> {
        (!self.overflow).then_some(Notify::OneSender)
    }

    /// Closes the channel if there are no receivers left, active or inactive.
    ///
    /// Returns `true` if this call closed the channel, as [`State::close`] does.
    fn close_unreceivable(&mut self) -> bool {
        self.receiver_count == 0 && self.inactive_receiver_count == 0 && self.close()
    }

    /// Send sequence number of the next message.
    fn tail_pos(&self) -> u64 {
        self.head_pos + self.queue.len() as u64
    }
}

/// Which of the operations waiting on a channel are to be notified of a change to its state, once
/// the state is let go of.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Notify {
    /// One sender: there is room for its message, or an active receiver to get it. The sender
    /// notifies the next one if it leaves room.
    OneSender,
    /// Every sender: each is to try again, and so to send, to fail or to go on waiting, and none
    /// relies on another to notify it.
    Senders,
    /// Every sender and every receiver: the channel is closed.
    Everyone,
}
