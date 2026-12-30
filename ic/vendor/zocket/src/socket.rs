//! The type that the calls on a socket are methods of.

use std::{
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, RawFd},
        unix::net::SocketAddr,
    },
};

#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::{Domain, options::SO_PASSRIGHTS};
use crate::{Message, PeerCredentials, SocketType, control};

/// A socket, with calls that std has no stable API for.
///
/// This wraps a socket that std or an async runtime made. `S` is that socket, a reference to it, or
/// its file descriptor. Creating a `Socket` makes no system call. So a program that keeps its
/// socket elsewhere can wrap a reference to it for each call.
///
/// Only a unix socket passes file descriptors and credentials. Bytes alone go over a socket of any
/// domain, such as a TCP one.
///
/// # Example
///
/// ```
/// use std::os::{fd::OwnedFd, unix::net::UnixStream};
///
/// use zocket::{Socket, SocketType};
///
/// let (stream, _peer) = UnixStream::pair()?;
/// assert_eq!(Socket::new(&stream).socket_type()?, SocketType::STREAM);
///
/// let socket = Socket::new(OwnedFd::from(stream));
/// assert_eq!(socket.socket_type()?, SocketType::STREAM);
/// let _stream = UnixStream::from(socket.into_inner());
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Socket<S>(S);

impl<S> Socket<S>
where
    S: AsFd,
{
    /// A wrapper of `socket`.
    ///
    /// This doesn't check that `socket` is a socket. The calls on a file descriptor of anything
    /// else fail.
    pub const fn new(socket: S) -> Self {
        Self(socket)
    }

    /// Receives a message: bytes, which go into `buffer`, and the file descriptors that come along
    /// with them.
    ///
    /// This is one read of the socket. It waits only as long as the socket does. On a non-blocking
    /// socket, it fails with [`io::ErrorKind::WouldBlock`] if there is nothing to read. It is then
    /// for the caller to wait until the socket is readable, and to call it again. It fails with
    /// [`io::ErrorKind::Interrupted`] if a signal interrupts it, having read nothing.
    ///
    /// The message borrows `buffer`. [`Message::into_fds`] takes its file descriptors out, and
    /// leaves `buffer` free for other uses.
    ///
    /// A stream socket keeps no boundaries between messages. The message that this returns can hold
    /// the bytes of several sends, or some of those of one.
    ///
    /// On a stream socket, a message of no bytes, with room for some in `buffer`, is the end of the
    /// input: the peer closed its end, and all that it sent was read. On Linux and Android, a peer
    /// that closes its end without reading all that it was sent makes a read of a unix stream
    /// socket fail with `ECONNRESET` once all that it sent was read. This returns a message of no
    /// bytes then too. If the peer resets a TCP connection, this fails with the error. Such a reset
    /// can lose bytes that the peer sent.
    ///
    /// The file descriptors are close-on-exec, so that no program that the process executes
    /// inherits them. Apple's platforms, and some others, such as Solaris, have no way to receive
    /// them so. There, they are made close-on-exec right after the read, and a program that another
    /// thread executes in between may inherit them.
    ///
    /// A read has room for [`Message::MAX_FDS`] file descriptors. It hands out no other control
    /// data than these and, on Linux and Android, the credentials of the sender. The kernel may
    /// pass along other file descriptors, such as that of the sender's process for a socket that
    /// asks for it (`SO_PASSPIDFD`). The read closes these.
    ///
    /// # Errors
    ///
    /// The error of the read. On FreeBSD and Apple's platforms, a read fails if the kernel can't
    /// give the process the file descriptors that came along with the bytes (see
    /// [`Message::is_control_truncated`]).
    ///
    /// # Example
    ///
    /// ```
    /// use std::os::unix::net::UnixDatagram;
    ///
    /// use zocket::{Message, Socket};
    ///
    /// let (client, server) = UnixDatagram::pair()?;
    /// Socket::new(&client).send(&Message::new(b"hello"))?;
    ///
    /// let mut buffer = [0; 4];
    /// let message = Socket::new(&server).recv(&mut buffer)?;
    /// assert_eq!(&*message.bytes(), b"hell");
    /// assert!(message.is_truncated());
    /// assert!(message.fds().is_empty());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn recv<'a>(&self, buffer: &'a mut [u8]) -> io::Result<Message<'a>> {
        self.borrowed()
            .recv_with_space::<{ control::RECV_SPACE }>(buffer)
    }

    /// Receives a message as [`recv`](Self::recv) does, but closes the file descriptors that come
    /// along with its bytes. This is for a socket that expects none.
    ///
    /// The message never has file descriptors. [`Message::is_control_truncated`] tells if some came
    /// along. It is also true if the kernel drops other control data for want of room. So it
    /// doesn't tell alone that the peer sent file descriptors.
    ///
    /// The read closes the file descriptors that the kernel gives the process. On Linux and
    /// Android, these are a few at most, because the kernel closes the others itself. There,
    /// `set_pass_fds` has a socket refuse file descriptors, so that none come along.
    ///
    /// On Linux and Android, the read has room for the credentials of the sender alone, for a
    /// socket that asks for them (see `set_pass_credentials`). Other control data that the socket
    /// asks for takes room too, and the kernel drops what doesn't fit. It writes a timestamp
    /// (`SO_TIMESTAMP`) before the credentials, and the file descriptor of the sender's process
    /// (`SO_PASSPIDFD`) after them. So a timestamp takes the room of the credentials, and the
    /// kernel drops these. Datagram and seqpacket sockets get timestamps. If you need the
    /// credentials that come over such a socket, read it with [`recv`](Self::recv). It has room for
    /// both. Neither method hands out timestamps or pidfds.
    ///
    /// # Errors
    ///
    /// As [`recv`](Self::recv)'s.
    ///
    /// # Example
    ///
    /// ```
    /// use std::os::{fd::AsFd, unix::net::UnixStream};
    ///
    /// use zocket::{Message, Socket};
    ///
    /// let (client, server) = UnixStream::pair()?;
    /// let (pipe, _) = std::io::pipe()?;
    /// Socket::new(&client).send(&Message::new(b"hello").with_fds(&[pipe.as_fd()]))?;
    ///
    /// let mut buffer = [0; 16];
    /// let message = Socket::new(&server).recv_without_fds(&mut buffer)?;
    /// assert_eq!(&*message.bytes(), b"hello");
    /// assert!(message.fds().is_empty());
    /// assert!(message.is_control_truncated());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn recv_without_fds<'a>(&self, buffer: &'a mut [u8]) -> io::Result<Message<'a>> {
        self.borrowed()
            .recv_with_space::<{ control::RECV_SPACE_WITHOUT_FDS }>(buffer)
            .map(Message::without_fds)
    }

    /// Sends `message`. The output is the number of bytes sent.
    ///
    /// This is one write of the socket. It waits only as long as the socket does. On a non-blocking
    /// socket, it fails with [`io::ErrorKind::WouldBlock`] if the socket has no room for any of the
    /// bytes. It is then for the caller to wait until the socket is writable, and to call it again.
    /// It fails with [`io::ErrorKind::Interrupted`] if a signal interrupts it, having sent nothing.
    ///
    /// A stream socket may take only some of the bytes. The file descriptors went along with those,
    /// so the caller sends the rest of the bytes without them. As long as the socket has too little
    /// room for all of the file descriptors, it takes nothing, like a socket without any room.
    ///
    /// On Apple's platforms, a unix stream socket without room never turns writable if the receive
    /// buffer of its peer is smaller than its own low-water mark (`SO_SNDLOWAT`). In that case,
    /// call this again after a while, rather than wait for that.
    ///
    /// The kernels of Apple's platforms and NetBSD fail a send with `EMSGSIZE` if the socket has
    /// too little room left for the control data. This waits for room then, or fails with
    /// [`io::ErrorKind::WouldBlock`]. But if the control data is at least as large as the low-water
    /// mark, this returns the error without another try. So don't lower the mark of a socket that
    /// you send file descriptors over.
    ///
    /// File descriptors and credentials go along only with bytes. A send of them with no bytes
    /// fails on a socket of any type. On Linux, a stream socket would drop them. On FreeBSD, it
    /// would pass them along with no bytes. A read would take that for the end of the input. A
    /// message of no bytes, with nothing along with them, sends nothing over a stream socket. Over
    /// a socket of datagrams, it sends a datagram of no bytes.
    ///
    /// A write to a peer that closed its end fails, rather than raise `SIGPIPE`, because it goes
    /// with `MSG_NOSIGNAL`. Apple's platforms have that flag from macOS 11 and iOS 14 on. Some
    /// other platforms, such as Redox, have none. There, the write raises `SIGPIPE`, unless the
    /// socket has `SO_NOSIGPIPE` set or the process ignores the signal. A Rust program ignores it
    /// by default.
    ///
    /// # Errors
    ///
    /// The error of the write, or one of these kinds:
    ///
    /// * [`io::ErrorKind::InvalidInput`] if the message has more file descriptors than
    ///   [`Message::MAX_FDS`], credentials without a process ID, or no bytes for what goes along
    ///   with them. On DragonFly, also if it has both file descriptors and credentials.
    /// * [`io::ErrorKind::WriteZero`] if the message has bytes, and the socket took none of them.
    ///
    /// # Example
    ///
    /// ```
    /// use std::{
    ///     io::IoSlice,
    ///     os::{fd::AsFd, unix::net::UnixStream},
    /// };
    ///
    /// use zocket::{Message, Socket};
    ///
    /// let (client, server) = UnixStream::pair()?;
    /// let (pipe, _) = std::io::pipe()?;
    ///
    /// let buffers = [IoSlice::new(b"he"), IoSlice::new(b"llo")];
    /// let fds = [pipe.as_fd()];
    /// let message = Message::vectored(&buffers).with_fds(&fds);
    /// assert_eq!(Socket::new(&client).send(&message)?, 5);
    ///
    /// let mut buffer = [0; 16];
    /// let message = Socket::new(&server).recv(&mut buffer)?;
    /// assert_eq!(&*message.bytes(), b"hello");
    /// assert_eq!(message.fds().len(), 1);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn send(&self, message: &Message<'_>) -> io::Result<usize> {
        self.borrowed().send_message(message, None)
    }

    /// Sends `message` to the unix socket at `address`. The output is the number of bytes sent.
    ///
    /// This sends as [`send`](Self::send) does, but over a socket that isn't connected. It is how a
    /// service sends a datagram to its service manager, such as a notification to systemd
    /// (`sd_notify(3)`).
    ///
    /// # Errors
    ///
    /// As [`send`](Self::send)'s, or an [`io::ErrorKind::InvalidInput`] error if `address` is
    /// unnamed, or its path is too long to end with a nul byte. An unnamed address names no socket
    /// to send to.
    ///
    /// # Example
    ///
    /// ```
    /// use std::os::unix::net::UnixDatagram;
    ///
    /// use zocket::{Message, Socket};
    ///
    /// let dir = std::env::temp_dir().join(format!("zocket-doc-{}", std::process::id()));
    /// std::fs::create_dir_all(&dir)?;
    /// let path = dir.join("socket");
    /// # let _ = std::fs::remove_file(&path);
    /// let server = UnixDatagram::bind(&path)?;
    /// let client = UnixDatagram::unbound()?;
    ///
    /// let address = server.local_addr()?;
    /// Socket::new(&client).send_to(&Message::new(b"READY=1"), &address)?;
    ///
    /// let mut buffer = [0; 16];
    /// let message = Socket::new(&server).recv(&mut buffer)?;
    /// assert_eq!(&*message.bytes(), b"READY=1");
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn send_to(&self, message: &Message<'_>, address: &SocketAddr) -> io::Result<usize> {
        self.borrowed().send_message(message, Some(address))
    }

    /// The credentials of the peer of this unix socket: those that the process at the other end had
    /// as it connected, or as it made the pair of sockets.
    ///
    /// | Platform | User and group | Process ID | Others |
    /// |---|---|---|---|
    /// | Linux | `SO_PEERCRED` | `SO_PEERCRED` | `SO_PEERPIDFD`, `SO_PEERGROUPS` |
    /// | Android | `SO_PEERCRED` | `SO_PEERCRED` | |
    /// | Apple's platforms | `getpeereid(3)` | `LOCAL_PEERPID`, until the peer closes its end | |
    /// | FreeBSD | `getpeereid(3)` | `LOCAL_PEERCRED`, from FreeBSD 13 on | |
    /// | DragonFly | `getpeereid(3)` | | |
    /// | NetBSD | `getpeereid(3)` | `LOCAL_PEEREID` | |
    /// | OpenBSD | `getpeereid(3)` | `SO_PEERCRED` | |
    ///
    /// # Errors
    ///
    /// The error of the calls. They fail if the file descriptor is not a socket, or if the socket
    /// holds no credentials of a peer. A socket that isn't connected holds none. Neither does a
    /// socket of datagrams that `connect(2)` connected. The error is then `ENOTCONN`
    /// ([`io::ErrorKind::NotConnected`]) or `EINVAL`, depending on the platform and on the type of
    /// the socket. For a socket of datagrams on DragonFly, it is `EOPNOTSUPP`
    /// ([`io::ErrorKind::Unsupported`]). On a platform that the table above doesn't list, this
    /// fails with an [`io::ErrorKind::Unsupported`] error.
    ///
    /// # Example
    ///
    /// ```
    /// use std::os::unix::net::UnixStream;
    ///
    /// use zocket::Socket;
    ///
    /// let (stream, _peer) = UnixStream::pair()?;
    ///
    /// # // The platforms that the table above lists: the others fail the call.
    /// # #[cfg(any(
    /// #     target_os = "linux",
    /// #     target_os = "android",
    /// #     target_vendor = "apple",
    /// #     target_os = "freebsd",
    /// #     target_os = "dragonfly",
    /// #     target_os = "netbsd",
    /// #     target_os = "openbsd",
    /// # ))]
    /// # {
    /// let credentials = Socket::new(&stream).peer_credentials()?;
    /// // The peer is this process, which made the pair.
    /// if let Some(pid) = credentials.pid {
    ///     assert_eq!(pid.as_raw(), std::process::id());
    /// }
    /// # }
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn peer_credentials(&self) -> io::Result<PeerCredentials> {
        PeerCredentials::of(self.borrowed())
    }

    /// Sets whether this unix socket receives the credentials of the sender along with each message
    /// (`SO_PASSCRED`). [`Message::credentials`] tells them.
    ///
    /// This method is only available on Linux and Android.
    ///
    /// # Errors
    ///
    /// The error of the call. It fails if the file descriptor is not a socket.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn set_pass_credentials(&self, pass: bool) -> io::Result<()> {
        let value = libc::c_int::from(pass);
        // SAFETY: The option is a `c_int`.
        unsafe { self.set_option(libc::SOL_SOCKET, libc::SO_PASSCRED, &value) }
    }

    /// Sets whether this unix socket takes the file descriptors that its peer sends it
    /// (`SO_PASSRIGHTS`). A socket takes them by default.
    ///
    /// A send of file descriptors to a socket that doesn't take them fails with
    /// [`io::ErrorKind::PermissionDenied`] (`EPERM`), so that none are queued in it. A connection
    /// that a listening socket accepts takes them if the listener did when the client connected. So
    /// setting this on a listener leaves the connections that already wait to be accepted as they
    /// are.
    ///
    /// This method is only available on Linux and Android.
    ///
    /// # Errors
    ///
    /// The error of the call. Before Linux 6.16, the kernel has no such option, and the call fails
    /// with `ENOPROTOOPT`. For a socket other than a unix one, it fails with
    /// [`io::ErrorKind::Unsupported`] (`EOPNOTSUPP`).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn set_pass_fds(&self, pass: bool) -> io::Result<()> {
        let value = libc::c_int::from(pass);
        // SAFETY: The option is a `c_int`.
        unsafe { self.set_option(libc::SOL_SOCKET, SO_PASSRIGHTS, &value) }
    }

    /// The type of the socket (`SO_TYPE`).
    ///
    /// # Errors
    ///
    /// The error of the call. It fails if the file descriptor is not a socket.
    ///
    /// # Example
    ///
    /// ```
    /// use std::os::unix::net::{UnixDatagram, UnixStream};
    ///
    /// use zocket::{Socket, SocketType};
    ///
    /// let (stream, _) = UnixStream::pair()?;
    /// assert_eq!(Socket::new(&stream).socket_type()?, SocketType::STREAM);
    ///
    /// let (datagrams, _) = UnixDatagram::pair()?;
    /// assert_eq!(Socket::new(&datagrams).socket_type()?, SocketType::DGRAM);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn socket_type(&self) -> io::Result<SocketType> {
        // SAFETY: The option is a `c_int`.
        unsafe { self.option(libc::SOL_SOCKET, libc::SO_TYPE) }.map(SocketType::from_raw)
    }

    /// The domain of the socket (`SO_DOMAIN`): the family of its addresses.
    ///
    /// This method is only available on Linux and Android.
    ///
    /// # Errors
    ///
    /// The error of the call. It fails if the file descriptor is not a socket.
    ///
    /// # Example
    ///
    /// ```
    /// use std::{
    ///     net::{Ipv4Addr, TcpListener},
    ///     os::unix::net::UnixStream,
    /// };
    ///
    /// use zocket::{Domain, Socket};
    ///
    /// let (stream, _) = UnixStream::pair()?;
    /// assert_eq!(Socket::new(&stream).domain()?, Domain::UNIX);
    ///
    /// let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    /// assert_eq!(Socket::new(&listener).domain()?, Domain::INET);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn domain(&self) -> io::Result<Domain> {
        // SAFETY: The option is a `c_int`.
        unsafe { self.option(libc::SOL_SOCKET, libc::SO_DOMAIN) }.map(Domain::from_raw)
    }

    /// Whether the socket is listening for connections (`SO_ACCEPTCONN`).
    ///
    /// This method is only available on Linux and Android.
    ///
    /// # Errors
    ///
    /// The error of the call. It fails if the file descriptor is not a socket.
    ///
    /// # Example
    ///
    /// ```
    /// use std::net::{Ipv4Addr, TcpListener, TcpStream};
    ///
    /// use zocket::Socket;
    ///
    /// let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    /// assert!(Socket::new(&listener).is_listening()?);
    ///
    /// let stream = TcpStream::connect(listener.local_addr()?)?;
    /// assert!(!Socket::new(&stream).is_listening()?);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn is_listening(&self) -> io::Result<bool> {
        // SAFETY: The option is a `c_int`.
        unsafe { self.option::<libc::c_int>(libc::SOL_SOCKET, libc::SO_ACCEPTCONN) }
            .map(|listening| listening != 0)
    }

    /// The socket that this wraps.
    pub const fn get_ref(&self) -> &S {
        &self.0
    }

    /// Unwraps the socket.
    pub fn into_inner(self) -> S {
        self.0
    }

    /// The same socket, by its file descriptor alone. The longer private methods are those of this
    /// type, so that their code is compiled once, whatever `S` is.
    pub(crate) fn borrowed(&self) -> Socket<BorrowedFd<'_>> {
        Socket(self.as_fd())
    }
}

impl<S> AsFd for Socket<S>
where
    S: AsFd,
{
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl<S> AsRawFd for Socket<S>
where
    S: AsFd,
{
    fn as_raw_fd(&self) -> RawFd {
        self.as_fd().as_raw_fd()
    }
}
