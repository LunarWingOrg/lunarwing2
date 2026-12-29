// Moved from the async-broadcast crate; see `LICENSE` for its copyright notices.

use std::{error, fmt};

/// The error returned by [`Sender::broadcast`]. It holds the message that was not sent.
///
/// It means that the channel is closed, or that there are no active receivers and
/// [`Sender::set_await_active`] turned off waiting for one.
///
/// [`Sender::broadcast`]: super::Sender::broadcast
/// [`Sender::set_await_active`]: super::Sender::set_await_active
#[derive(PartialEq, Eq, Clone, Copy)]
pub struct SendError<T>(pub T);

impl<T> SendError<T> {
    /// Returns the message that was not sent.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> error::Error for SendError<T> {}

impl<T> fmt::Debug for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SendError(..)")
    }
}

impl<T> fmt::Display for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sending into a closed channel")
    }
}

/// The error returned by [`Sender::try_broadcast`]. Each variant holds the message that was not
/// sent.
///
/// [`Sender::try_broadcast`]: super::Sender::try_broadcast
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum TrySendError<T> {
    /// The channel is full and overflow mode is off.
    Full(T),

    /// The channel is closed.
    Closed(T),

    /// There are no active receivers, only inactive ones.
    Inactive(T),
}

impl<T> TrySendError<T> {
    /// Returns the message that was not sent.
    pub fn into_inner(self) -> T {
        match self {
            TrySendError::Full(t) => t,
            TrySendError::Closed(t) => t,
            TrySendError::Inactive(t) => t,
        }
    }

    /// Whether the error is [`TrySendError::Full`].
    pub fn is_full(&self) -> bool {
        match self {
            TrySendError::Full(_) => true,
            TrySendError::Closed(_) | TrySendError::Inactive(_) => false,
        }
    }

    /// Whether the error is [`TrySendError::Closed`].
    pub fn is_closed(&self) -> bool {
        match self {
            TrySendError::Full(_) | TrySendError::Inactive(_) => false,
            TrySendError::Closed(_) => true,
        }
    }

    /// Whether the error is [`TrySendError::Inactive`]: there are no active receivers.
    pub fn is_disconnected(&self) -> bool {
        match self {
            TrySendError::Full(_) | TrySendError::Closed(_) => false,
            TrySendError::Inactive(_) => true,
        }
    }
}

impl<T> error::Error for TrySendError<T> {}

impl<T> fmt::Debug for TrySendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            TrySendError::Full(..) => write!(f, "Full(..)"),
            TrySendError::Closed(..) => write!(f, "Closed(..)"),
            TrySendError::Inactive(..) => write!(f, "Inactive(..)"),
        }
    }
}

impl<T> fmt::Display for TrySendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            TrySendError::Full(..) => write!(f, "sending into a full channel"),
            TrySendError::Closed(..) => write!(f, "sending into a closed channel"),
            TrySendError::Inactive(..) => write!(f, "sending into the void (no active receivers)"),
        }
    }
}

/// The error returned by [`Receiver::recv`].
///
/// [`Receiver::recv`]: super::Receiver::recv
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum RecvError {
    /// Messages were dropped from the channel before this receiver got to them, in overflow mode or
    /// after a capacity reduction.
    ///
    /// Holds the number of messages missed. The receiver continues from the oldest message still in
    /// the channel.
    Overflowed(u64),

    /// The channel is closed and has no messages left for this receiver.
    Closed,
}

impl error::Error for RecvError {}

impl fmt::Display for RecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Overflowed(n) => write!(f, "receiving skipped {} messages", n),
            Self::Closed => write!(f, "receiving from an empty and closed channel"),
        }
    }
}

/// The error returned by [`Receiver::try_recv`].
///
/// [`Receiver::try_recv`]: super::Receiver::try_recv
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum TryRecvError {
    /// Messages were dropped from the channel before this receiver got to them, in overflow mode or
    /// after a capacity reduction.
    ///
    /// Holds the number of messages missed. The receiver continues from the oldest message still in
    /// the channel.
    Overflowed(u64),

    /// There is no message for this receiver yet, and the channel is not closed.
    Empty,

    /// The channel is closed and has no messages left for this receiver.
    Closed,
}

impl TryRecvError {
    /// Whether the error is [`TryRecvError::Empty`].
    pub fn is_empty(&self) -> bool {
        match self {
            TryRecvError::Empty => true,
            TryRecvError::Closed => false,
            TryRecvError::Overflowed(_) => false,
        }
    }

    /// Whether the error is [`TryRecvError::Closed`].
    pub fn is_closed(&self) -> bool {
        match self {
            TryRecvError::Empty => false,
            TryRecvError::Closed => true,
            TryRecvError::Overflowed(_) => false,
        }
    }

    /// Whether the error is [`TryRecvError::Overflowed`]: the receiver missed messages.
    pub fn is_overflowed(&self) -> bool {
        match self {
            TryRecvError::Empty => false,
            TryRecvError::Closed => false,
            TryRecvError::Overflowed(_) => true,
        }
    }
}

impl error::Error for TryRecvError {}

impl fmt::Display for TryRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            TryRecvError::Empty => write!(f, "receiving from an empty channel"),
            TryRecvError::Closed => write!(f, "receiving from an empty and closed channel"),
            TryRecvError::Overflowed(n) => {
                write!(f, "receiving operation observed {} lost messages", n)
            }
        }
    }
}
