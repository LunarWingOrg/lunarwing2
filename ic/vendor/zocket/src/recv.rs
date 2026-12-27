//! Reads of a socket, with the file descriptors and credentials that come along with the bytes.

use std::{
    io::{self, IoSliceMut},
    mem,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
};

#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::Credentials;
use crate::control;

/// Receives bytes from the unix socket `socket` into `buffer`, with the file descriptors that come
/// along with them.
///
/// This is one read of the socket. It waits only as long as `socket` does: on a non-blocking
/// socket, it fails with [`io::ErrorKind::WouldBlock`] if there is nothing to read, and it is for
/// the caller to wait until the socket is readable and to call it again. It fails with
/// [`io::ErrorKind::Interrupted`] if a signal interrupts it, having read nothing.
///
/// On a stream socket, 0 bytes, with room for some in `buffer`, is the end of the input: the peer
/// closed its end, and all that it sent was read. On Linux and Android, a peer that closes its end
/// without reading all that it was sent makes a read of a stream socket fail with `ECONNRESET` once
/// all that it sent was read, which this returns as 0 bytes too.
///
/// The file descriptors are close-on-exec, so that no program that the process executes inherits
/// them. Apple's platforms, and some others, such as Solaris, have no way to receive them so: there
/// they are made close-on-exec right after the read, and a program that another thread executes in
/// between may inherit them. A read has room for [`MAX_FDS`](crate::MAX_FDS) of them. It hands out
/// no control data but the file descriptors and, on Linux and Android, the credentials of the
/// sender, and closes any other file descriptor that the kernel passes along, such as that of the
/// sender's process for a socket that asks for it (`SO_PASSPIDFD`).
///
/// # Errors
///
/// The error of the read. On FreeBSD and Apple's platforms, a read fails if the kernel can't give
/// the process the file descriptors that came along with the bytes (see
/// [`Received::control_truncated`]).
///
/// # Example
///
/// ```
/// use std::{io::IoSlice, os::unix::net::UnixDatagram};
///
/// let (client, server) = UnixDatagram::pair()?;
/// zocket::sendmsg(&client, &[IoSlice::new(b"hello")], &[])?;
///
/// let mut buffer = [0; 4];
/// let received = zocket::recvmsg(&server, &mut buffer)?;
/// assert_eq!(&buffer[..received.len], b"hell");
/// assert!(received.truncated);
/// assert!(received.fds.is_empty());
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn recvmsg(socket: impl AsFd, buffer: &mut [u8]) -> io::Result<Received> {
    recv::<{ control::RECV_SPACE }>(socket.as_fd(), buffer)
}

/// Receives bytes from the unix socket `socket` into `buffer`, as [`recvmsg`] does, but none of the
/// file descriptors that come along with them, for a socket that takes none.
///
/// On Linux and Android, the read has no room for them, so that the kernel closes them rather than
/// give them to the process. Elsewhere, the read takes them, as not every kernel closes those that
/// a read has no room for, and closes them. Either way, [`Received::fds`] is empty, and
/// [`Received::control_truncated`] is set where some came along. It is also set where the kernel
/// drops other control data for want of room (see below), so it doesn't tell alone that the peer
/// sent file descriptors.
///
/// On Linux and Android, the read has room for the credentials of the sender alone, which a socket
/// that asks for them gets (see `set_pass_credentials`). The kernel gives the process a few file
/// descriptors in that room where the socket doesn't, and this closes them too. Other control data
/// that the socket asks for takes room too, and the kernel drops what doesn't fit. It writes a
/// timestamp (`SO_TIMESTAMP`), which datagram and seqpacket sockets get, before the credentials,
/// and the file descriptor of the sender's process (`SO_PASSPIDFD`) after them, so that a
/// timestamp takes the room of the credentials, which the kernel then drops. A socket that gets
/// timestamps and needs the credentials is read with [`recvmsg`], which has room for both. Neither
/// function hands out timestamps or pidfds.
///
/// # Errors
///
/// As [`recvmsg`]'s.
///
/// # Example
///
/// ```
/// use std::{
///     io::IoSlice,
///     os::{fd::AsFd, unix::net::UnixStream},
/// };
///
/// let (client, server) = UnixStream::pair()?;
/// let (pipe, _) = std::io::pipe()?;
/// zocket::sendmsg(&client, &[IoSlice::new(b"hello")], &[pipe.as_fd()])?;
///
/// let mut buffer = [0; 16];
/// let received = zocket::recvmsg_without_fds(&server, &mut buffer)?;
/// assert_eq!(&buffer[..received.len], b"hello");
/// assert!(received.fds.is_empty());
/// assert!(received.control_truncated);
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn recvmsg_without_fds(socket: impl AsFd, buffer: &mut [u8]) -> io::Result<Received> {
    let mut received = recv::<{ control::RECV_SPACE_WITHOUT_FDS }>(socket.as_fd(), buffer)?;
    received.control_truncated |= !received.fds.is_empty();
    received.fds.clear();

    Ok(received)
}

/// Receives bytes from `socket` into `buffer`, with room for `N` bytes of control messages.
fn recv<const N: usize>(socket: BorrowedFd<'_>, buffer: &mut [u8]) -> io::Result<Received> {
    let mut iov = [IoSliceMut::new(buffer)];
    let mut control = control::Buffer::<N>::new();
    // SAFETY: All zeros is a valid `msghdr`: null pointers, zero lengths, and the padding that some
    // platforms have.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    // `IoSliceMut` has the layout of an `iovec` on unix.
    msg.msg_iov = iov.as_mut_ptr().cast();
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = N as _;

    // SAFETY: `msg` points to `iov`, which points to `buffer`, and to `control`, each with room for
    // as many bytes as it says, all of which outlive the call, and `socket` stays open for as long
    // as the call lasts.
    let len = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, control::RECV_FLAGS) };
    let Ok(len) = usize::try_from(len) else {
        let e = io::Error::last_os_error();
        // A read of nothing is the end of the input, as with any other stream socket, which the
        // caller tells apart from an error. On Linux, a peer that closes its socket while bytes
        // that it was sent are still unread in it makes a read fail with ECONNRESET instead, but on
        // a stream socket only once the reads before it took all that the peer sent, and the reads
        // after it read nothing: that is the end of the input too, with nothing lost. A socket of
        // datagrams fails so before its datagrams are read, which the reads after it take.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if e.raw_os_error() == Some(libc::ECONNRESET)
            && crate::socket_type(socket).ok() == Some(crate::SocketType::STREAM)
        {
            return Ok(Received {
                len: 0,
                fds: Vec::new(),
                truncated: false,
                control_truncated: false,
                credentials: None,
            });
        }

        return Err(e);
    };
    // SAFETY: `msg` is what the call returned, with the control messages that it wrote, and the
    // file descriptors in them, which nothing owns yet.
    let read = unsafe { control::read(&msg) };

    Ok(Received {
        len,
        fds: read.fds,
        truncated: msg.msg_flags & libc::MSG_TRUNC != 0,
        control_truncated: read.dropped || msg.msg_flags & libc::MSG_CTRUNC != 0,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        credentials: read.credentials,
    })
}

/// What one read of a socket received: see [`recvmsg`].
#[derive(Debug)]
#[non_exhaustive]
pub struct Received {
    /// How many bytes came, at the start of the buffer.
    pub len: usize,
    /// The file descriptors that came along with the bytes, in the order that they were sent.
    pub fds: Vec<OwnedFd>,
    /// Whether the datagram that came was longer than the buffer, which holds as much of it as it
    /// has room for: the rest is lost.
    ///
    /// The bytes of a stream that don't fit in the buffer stay in the socket for the next read, so
    /// a read of a stream socket is never truncated.
    pub truncated: bool,
    /// Whether some of the control data that came along with the bytes was dropped: file
    /// descriptors, which are then missing from [`fds`](Self::fds), credentials, or other control
    /// data that the socket asks for.
    ///
    /// The kernel drops what a read has no room for. That can be control data that the kernel adds
    /// itself for a socket that asks for it, such as a timestamp (`SO_TIMESTAMP`) or the file
    /// descriptor of the sender's process (`SO_PASSPIDFD`), above all in a read of
    /// [`recvmsg_without_fds`], which has little room on Linux and Android. That function also
    /// sets this where it closes the file descriptors that came along. So this can be set where
    /// the peer sent no file descriptors, and doesn't tell alone that it did.
    ///
    /// On Linux and Android, the kernel drops the file descriptors that it can't give the process,
    /// such as when the process has as many open as its limit (`RLIMIT_NOFILE`) allows, or when a
    /// security module refuses it one, and the read takes the bytes all the same. On FreeBSD and
    /// Apple's platforms, the read fails instead, and drops the file descriptors, but leaves the
    /// bytes in the socket: the next read takes them, without their file descriptors and without
    /// this flag.
    pub control_truncated: bool,
    /// The credentials of the process that sent the bytes, if the socket receives them: see
    /// [`set_pass_credentials`](crate::set_pass_credentials).
    ///
    /// This field is only available on Linux and Android.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub credentials: Option<Credentials>,
}
