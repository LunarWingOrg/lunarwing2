//! A message: bytes, and what goes along with them.

use std::{
    borrow::Cow,
    io::IoSlice,
    os::fd::{BorrowedFd, OwnedFd},
    slice,
};

use libc::c_int;

#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::Credentials;
use crate::control::Incoming;

/// A message: bytes, and the file descriptors and credentials that go along with them.
///
/// [`Socket::send`] and [`Socket::send_to`] send one. [`Socket::recv`] and
/// [`Socket::recv_without_fds`] receive one. Only a unix socket passes anything along with the
/// bytes. A message of bytes alone goes over a socket of any domain, such as a TCP one.
///
/// A message to send borrows its bytes and its file descriptors. A received one borrows its bytes
/// from the buffer that they were read into, and owns its file descriptors. They are closed when it
/// is dropped, unless [`into_fds`](Self::into_fds) takes them out of it.
///
/// A received message can be sent on, under the same conditions as any other (see
/// [`Socket::send`]). If it has the credentials of its sender, the send claims these (see
/// `with_credentials`). The send then fails if the message has no bytes. A new message of its
/// [`bytes`](Self::bytes) and [`fds`](Self::fds) has no credentials.
///
/// # Example
///
/// ```
/// use std::os::{fd::AsFd, unix::net::UnixStream};
///
/// use zocket::{Message, Socket};
///
/// let (client, server) = UnixStream::pair()?;
/// let (reader, writer) = std::io::pipe()?;
///
/// let fds = [reader.as_fd(), writer.as_fd()];
/// let message = Message::new(b"hello").with_fds(&fds);
/// Socket::new(&client).send(&message)?;
///
/// let mut buffer = [0; 16];
/// let received = Socket::new(&server).recv(&mut buffer)?;
/// assert_eq!(received.bytes(), message.bytes());
/// assert_eq!(received.into_fds().len(), 2);
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// [`Socket::send`]: crate::Socket::send
/// [`Socket::send_to`]: crate::Socket::send_to
/// [`Socket::recv`]: crate::Socket::recv
/// [`Socket::recv_without_fds`]: crate::Socket::recv_without_fds
#[derive(Debug)]
#[must_use = "a message to send does nothing until it is sent, and a received one closes its file \
              descriptors when it is dropped"]
pub struct Message<'a> {
    pub(crate) bytes: Bytes<'a>,
    fds: Fds<'a>,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    credentials: Option<Credentials>,
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    own_credentials: bool,
    truncated: bool,
    control_truncated: bool,
}

impl<'a> Message<'a> {
    /// The most file descriptors that a message takes. A read has room for as many.
    ///
    /// Linux itself passes no more than 253 along with a message.
    pub const MAX_FDS: usize = 1024;

    /// A message of `bytes`, with nothing along with them.
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self::of(Bytes::One(bytes))
    }

    /// A message of the bytes of `buffers`, in order, with nothing along with them.
    pub const fn vectored(buffers: &'a [IoSlice<'a>]) -> Self {
        Self::of(Bytes::Many(buffers))
    }

    /// Passes the file descriptors `fds` along with the bytes, in order.
    ///
    /// This replaces the file descriptors that the message has already. It closes those of a
    /// received message.
    ///
    /// The receiver gets file descriptors of its own. They refer to the same open files.
    ///
    /// The send fails with an [`io::ErrorKind::InvalidInput`] error if `fds` are more than
    /// [`MAX_FDS`](Self::MAX_FDS).
    ///
    /// [`io::ErrorKind::InvalidInput`]: std::io::ErrorKind::InvalidInput
    pub fn with_fds(mut self, fds: &'a [BorrowedFd<'a>]) -> Self {
        self.fds = Fds::Borrowed(fds);

        self
    }

    /// Passes `credentials` along with the bytes.
    ///
    /// The receiver gets credentials only if its socket receives them (see
    /// [`Socket::set_pass_credentials`]). It then gets those of the sender with each message that
    /// has none. So a process passes credentials to claim others than its own, such as those of a
    /// process that it acts for. The kernel lets it do so if it is privileged enough.
    ///
    /// A stream socket may take only some of the bytes, and passes the credentials along with those
    /// alone. So the rest of the bytes needs them too.
    ///
    /// The send fails with an [`io::ErrorKind::PermissionDenied`] error if the process may not
    /// claim `credentials`. It fails with an [`io::ErrorKind::InvalidInput`] error if they have no
    /// process ID.
    ///
    /// This method is only available on Linux and Android.
    ///
    /// [`Socket::set_pass_credentials`]: crate::Socket::set_pass_credentials
    /// [`io::ErrorKind::PermissionDenied`]: std::io::ErrorKind::PermissionDenied
    /// [`io::ErrorKind::InvalidInput`]: std::io::ErrorKind::InvalidInput
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn with_credentials(mut self, credentials: Credentials) -> Self {
        self.credentials = Some(credentials);

        self
    }

    /// Passes the credentials of the process along with the bytes.
    ///
    /// The kernel attaches them to the bytes (`SCM_CREDS`). This is for a receiver that
    /// authenticates its peers by the credentials of their messages, such as the D-Bus daemon.
    ///
    /// DragonFly passes no file descriptors along with credentials. There, the send of a message
    /// with both fails with an [`io::ErrorKind::InvalidInput`] error.
    ///
    /// This method is only available on FreeBSD and DragonFly.
    ///
    /// [`io::ErrorKind::InvalidInput`]: std::io::ErrorKind::InvalidInput
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    pub fn with_own_credentials(mut self) -> Self {
        self.own_credentials = true;

        self
    }

    /// The bytes.
    ///
    /// Those of a [`vectored`](Self::vectored) message are copied out of its buffers. Those of any
    /// other message are borrowed.
    pub fn bytes(&self) -> Cow<'a, [u8]> {
        match self.bytes {
            Bytes::One(bytes) => Cow::Borrowed(bytes),
            Bytes::Many(buffers) => buffers
                .iter()
                .flat_map(|buffer| buffer.iter().copied())
                .collect(),
        }
    }

    /// The file descriptors that go along with the bytes, in order.
    pub const fn fds(&self) -> &[BorrowedFd<'_>] {
        match &self.fds {
            Fds::Borrowed(fds) => fds,
            // SAFETY: Both types have the representation of a file descriptor, so the slices have
            // the same layout. The file descriptors stay open for as long as the output borrows
            // `self`, which owns them.
            Fds::Owned(fds) => unsafe {
                slice::from_raw_parts(fds.as_ptr().cast::<BorrowedFd<'_>>(), fds.len())
            },
        }
    }

    /// Takes out the file descriptors that came along with the bytes of a received message, in the
    /// order that they were sent.
    ///
    /// A message to send only borrows its file descriptors, so there are none to take out of it.
    #[must_use = "the file descriptors are closed when they are dropped"]
    pub fn into_fds(self) -> Vec<OwnedFd> {
        match self.fds {
            Fds::Borrowed(_) => Vec::new(),
            Fds::Owned(fds) => fds,
        }
    }

    /// The credentials that go along with the bytes, if any.
    ///
    /// Those of a message to send are what [`with_credentials`](Self::with_credentials) set. Those
    /// of a received one are the credentials of the process that sent it, if the socket receives
    /// them (see [`Socket::set_pass_credentials`]).
    ///
    /// This method is only available on Linux and Android.
    ///
    /// [`Socket::set_pass_credentials`]: crate::Socket::set_pass_credentials
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub const fn credentials(&self) -> Option<Credentials> {
        self.credentials
    }

    /// Whether [`with_own_credentials`](Self::with_own_credentials) has the credentials of the
    /// process go along with the bytes.
    ///
    /// This method is only available on FreeBSD and DragonFly.
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    pub const fn has_own_credentials(&self) -> bool {
        self.own_credentials
    }

    /// Whether this is a received datagram that was longer than the buffer. The message then has as
    /// many of its bytes as the buffer has room for. The rest is lost.
    ///
    /// The bytes of a stream that don't fit in the buffer stay in the socket for the next read. So
    /// a message from a stream socket is never truncated.
    pub const fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Whether some of the control data that came along with the bytes of a received message was
    /// dropped: file descriptors, credentials, or other control data that the socket asks for.
    ///
    /// The kernel drops what a read has no room for. That can be control data that the kernel adds
    /// itself for a socket that asks for it, such as a timestamp (`SO_TIMESTAMP`) or the file
    /// descriptor of the sender's process (`SO_PASSPIDFD`). [`Socket::recv_without_fds`] has little
    /// room on Linux and Android. It also drops the file descriptors that it gets. So this doesn't
    /// tell alone that the peer sent file descriptors.
    ///
    /// On Linux and Android, the kernel also drops the file descriptors that it can't give the
    /// process, such as those beyond its limit of open ones (`RLIMIT_NOFILE`), or one that a
    /// security module refuses it. The read takes the bytes all the same. On FreeBSD and Apple's
    /// platforms, the read fails instead. It drops the file descriptors, but leaves the bytes in
    /// the socket. The next read takes the bytes, and doesn't tell that they had file descriptors.
    ///
    /// [`Socket::recv_without_fds`]: crate::Socket::recv_without_fds
    pub const fn is_control_truncated(&self) -> bool {
        self.control_truncated
    }

    /// The message of a read that received `bytes`, and `incoming` along with them. `flags` are
    /// those that the kernel set for it.
    pub(crate) fn received(bytes: &'a [u8], incoming: Incoming, flags: c_int) -> Self {
        Self {
            fds: Fds::Owned(incoming.fds),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            credentials: incoming.credentials,
            truncated: flags & libc::MSG_TRUNC != 0,
            control_truncated: incoming.dropped || flags & libc::MSG_CTRUNC != 0,
            ..Self::new(bytes)
        }
    }

    /// Closes the file descriptors that came along with the bytes, if any, and marks the control
    /// data as truncated then.
    pub(crate) fn without_fds(mut self) -> Self {
        self.control_truncated |= !self.fds().is_empty();
        self.fds = Fds::Borrowed(&[]);

        self
    }

    /// A message of `bytes`, with nothing along with them.
    const fn of(bytes: Bytes<'a>) -> Self {
        Self {
            bytes,
            fds: Fds::Borrowed(&[]),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            credentials: None,
            #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
            own_credentials: false,
            truncated: false,
            control_truncated: false,
        }
    }
}

/// The bytes of a message.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Bytes<'a> {
    /// Those of one buffer.
    One(&'a [u8]),
    /// Those of several buffers, in order.
    Many(&'a [IoSlice<'a>]),
}

/// The file descriptors of a message.
#[derive(Debug)]
enum Fds<'a> {
    /// Those of a message to send.
    Borrowed(&'a [BorrowedFd<'a>]),
    /// Those of a received message.
    Owned(Vec<OwnedFd>),
}
