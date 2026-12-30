//! Connecting a socket without waiting for the connection to be made.

#[cfg(not(windows))]
mod posix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use std::os::unix::net::{SocketAddr, UnixStream};
use std::{
    io,
    net::{self, TcpStream},
};

#[cfg(not(windows))]
use libc::{AF_INET, AF_INET6};
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

#[cfg(not(windows))]
use self::posix::StreamSocket;
#[cfg(windows)]
use self::windows::StreamSocket;
use crate::address::Address;

/// A non-blocking connection, made or still under way.
///
/// [`Connection::tcp`] makes one over TCP and, on unix platforms, `Connection::unix` makes one to a
/// unix socket. Neither waits for the connection to be made.
#[derive(Debug)]
#[non_exhaustive]
pub struct Connection<S> {
    /// The stream, non-blocking.
    pub stream: S,
    /// Whether the connection is still under way: the caller then waits for it to be made, or to
    /// fail, before it uses the stream. Otherwise, the connection is made, and the stream can be
    /// used at once.
    ///
    /// The stream turns writable once the connection is made or has failed, and its `take_error`
    /// then tells if it failed. A connection that failed may be reported otherwise: on some
    /// platforms, Apple's among them, `poll(2)` reports the stream hung up (`POLLHUP`) rather than
    /// writable, and on Windows, `select` reports it in its set of exceptions.
    ///
    /// A TCP connection is usually under way, as making it takes a round trip to the peer. Linux,
    /// Android, FreeBSD and Apple's platforms make a connection to a unix socket at once, or fail
    /// it, so there that one is never under way.
    pub under_way: bool,
}

#[cfg(unix)]
impl Connection<UnixStream> {
    /// A new non-blocking connection to the unix socket at `address`.
    ///
    /// This makes one attempt to connect a new stream socket. It doesn't wait for the listener to
    /// accept the connection. On Linux and Android, if the listener's accept queue is full, this
    /// fails at once with [`io::ErrorKind::WouldBlock`]. [`UnixStream::connect_addr`] would wait
    /// instead. So a listener that no longer accepts connections, such as a hung one, can't block
    /// the caller. The BSDs and Apple's platforms refuse a connection to a listener whose queue is
    /// full, blocking or not.
    ///
    /// Linux, Android, FreeBSD and Apple's platforms make a connection to a unix socket at once, or
    /// fail it. Another platform may leave it under way (`EINPROGRESS`). [`Connection::under_way`]
    /// tells whether it did.
    ///
    /// Like the sockets that std makes, the socket is close-on-exec. On Apple's platforms, FreeBSD,
    /// NetBSD and DragonFly, it has `SO_NOSIGPIPE` set, so that a write to it once its peer has
    /// gone fails rather than raise `SIGPIPE`. The stream stays non-blocking.
    /// [`UnixStream::set_nonblocking`] changes that.
    ///
    /// # Errors
    ///
    /// The error of the calls, such as one of these kinds:
    ///
    /// * [`io::ErrorKind::WouldBlock`] if the listener's accept queue is full, on Linux and
    ///   Android.
    /// * [`io::ErrorKind::ConnectionRefused`] if no one listens on the socket at `address`, or no
    ///   socket has its abstract name, or, on the BSDs and Apple's platforms, the listener's accept
    ///   queue is full.
    /// * [`io::ErrorKind::NotFound`] if no file exists at its path.
    ///
    /// Or an [`io::ErrorKind::InvalidInput`] error if `address` is unnamed, or its path is too long
    /// to end with a nul byte.
    ///
    /// # Example
    ///
    /// ```
    /// use std::{
    ///     io,
    ///     os::unix::net::{SocketAddr, UnixListener},
    /// };
    ///
    /// use zocket::Connection;
    ///
    /// let path = std::env::temp_dir().join(format!("zocket-example-{}", std::process::id()));
    /// let address = SocketAddr::from_pathname(&path)?;
    /// {
    ///     let _listener = UnixListener::bind_addr(&address)?;
    ///     let _connection = Connection::unix(&address)?;
    /// }
    ///
    /// // The socket file stays, but no one listens on it anymore.
    /// let error = Connection::unix(&address).unwrap_err();
    /// assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    /// std::fs::remove_file(&path)?;
    /// # Ok::<(), io::Error>(())
    /// ```
    pub fn unix(address: &SocketAddr) -> io::Result<Self> {
        let address = Address::try_from(address)?;

        StreamSocket::new(libc::AF_UNIX)?.connect(&address)
    }
}

impl Connection<TcpStream> {
    /// A new non-blocking TCP connection to `address`.
    ///
    /// This makes one attempt to connect a new socket. It doesn't wait for the connection to be
    /// made. That takes a round trip to the peer, so the connection is usually still under way.
    /// [`Connection::under_way`] tells whether it is.
    ///
    /// Like the sockets that std makes, the socket is close-on-exec on unix platforms. On Apple's
    /// platforms, FreeBSD, NetBSD and DragonFly, it has `SO_NOSIGPIPE` set, so that a write to it
    /// once its peer has gone fails rather than raise `SIGPIPE`. On Windows, no child process
    /// inherits it. The stream stays non-blocking. [`TcpStream::set_nonblocking`] changes that.
    ///
    /// # Errors
    ///
    /// The error of the call that makes the socket or of the one that connects it, such as
    /// [`io::ErrorKind::ConnectionRefused`] where the platform finds at once that no one listens at
    /// `address`. A connection that fails once it is under way fails later, and
    /// [`TcpStream::take_error`] then tells how.
    ///
    /// # Example
    ///
    /// ```
    /// use std::net::{Ipv4Addr, TcpListener};
    ///
    /// use zocket::Connection;
    ///
    /// let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    /// let connection = Connection::tcp(&listener.local_addr()?)?;
    ///
    /// // The listener takes the connection once it is made.
    /// let (_server, peer) = listener.accept()?;
    /// // If the connection was under way, the caller first waits until the stream is writable. It
    /// // does so with the async runtime that it runs on, for example.
    /// if !connection.under_way {
    ///     assert_eq!(connection.stream.local_addr()?, peer);
    /// }
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn tcp(address: &net::SocketAddr) -> io::Result<Self> {
        match address {
            net::SocketAddr::V4(address) => {
                StreamSocket::new(AF_INET)?.connect(&Address::from(address))
            }
            net::SocketAddr::V6(address) => {
                StreamSocket::new(AF_INET6)?.connect(&Address::from(address))
            }
        }
    }
}
