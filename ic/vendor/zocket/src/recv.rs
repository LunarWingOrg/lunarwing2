//! Reads of a socket, with the file descriptors and credentials that come along with the bytes.

use std::{
    io::{self, IoSliceMut},
    mem,
    os::fd::{AsRawFd, BorrowedFd},
};

#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::{Domain, SocketType};
use crate::{Message, Socket, control};

impl Socket<BorrowedFd<'_>> {
    /// Receives a message, its bytes into `buffer`, with room for `N` bytes of control messages.
    pub(crate) fn recv_with_space<'a, const N: usize>(
        self,
        buffer: &'a mut [u8],
    ) -> io::Result<Message<'a>> {
        let mut iov = [IoSliceMut::new(buffer)];
        let mut control = control::Buffer::<N>::new();
        // SAFETY: All zeros is a valid `msghdr`: null pointers, zero lengths, and the padding that
        // some platforms have.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        // `IoSliceMut` has the layout of an `iovec` on unix.
        msg.msg_iov = iov.as_mut_ptr().cast();
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = N as _;

        // SAFETY: `msg` points to `iov`, which points to `buffer`, and to `control`, each with room
        // for as many bytes as it says, all of which outlive the call, and the socket stays open
        // for as long as the call lasts.
        let len = unsafe { libc::recvmsg(self.as_raw_fd(), &mut msg, control::RECV_FLAGS) };
        let Ok(len) = usize::try_from(len) else {
            let e = io::Error::last_os_error();
            // On Linux, a peer that closes its end with bytes of ours unread in it makes our read
            // fail with ECONNRESET. A unix stream socket fails so only once the reads before took
            // all that the peer sent, and the reads after it read nothing. So this is the end of
            // the input, with nothing lost. A socket of datagrams fails so before its datagrams are
            // read, and the reset of a TCP connection can lose bytes that the peer sent. Those are
            // errors.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if e.raw_os_error() == Some(libc::ECONNRESET)
                && self.domain().ok() == Some(Domain::UNIX)
                && self.socket_type().ok() == Some(SocketType::STREAM)
            {
                return Ok(Message::new(&[]));
            }

            return Err(e);
        };
        // SAFETY: `msg` is what the call returned, with the control messages that it wrote, and the
        // file descriptors in them, which nothing owns yet.
        let incoming = unsafe { control::Incoming::read(&msg) };

        Ok(Message::received(&buffer[..len], incoming, msg.msg_flags))
    }
}
