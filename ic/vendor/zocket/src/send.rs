//! Writes to a socket, with what goes along with their bytes.

use std::{
    io::{self, IoSlice},
    mem,
    os::{
        fd::{AsRawFd, BorrowedFd},
        unix::net::SocketAddr,
    },
};

use crate::{Message, Socket, address::Address, control, message::Bytes};

impl Socket<BorrowedFd<'_>> {
    /// Sends `message`, to the socket at `address` if given, and otherwise to the peer of this one.
    pub(crate) fn send_message(
        self,
        message: &Message<'_>,
        address: Option<&SocketAddr>,
    ) -> io::Result<usize> {
        let mut control = control::Outgoing::new();
        control.push_fds(message.fds())?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(credentials) = message.credentials() {
            control.push_credentials(credentials)?;
        }
        #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
        if message.has_own_credentials() {
            control.push_own_credentials()?;
        }
        let address = address.map(Address::try_from).transpose()?;

        let buffer;
        let buffers = match message.bytes {
            Bytes::One(bytes) => {
                buffer = [IoSlice::new(bytes)];
                &buffer[..]
            }
            Bytes::Many(buffers) => buffers,
        };
        // Bytes alone, of one buffer at most, go with `send(2)`, which costs the kernel less than
        // `sendmsg(2)`: it copies in no message header and no array of buffers.
        if address.is_none() && control.is_empty() && buffers.len() <= 1 {
            return self.send_bytes(buffers.first().map_or(&[], |buffer| &buffer[..]));
        }
        let has_bytes = buffers.iter().any(|buffer| !buffer.is_empty());
        if !control.is_empty() && !has_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no bytes for the control data to go along with",
            ));
        }

        // Apple's platforms fail a send of no buffers (`EMSGSIZE`), so one of no bytes goes as one
        // of an empty buffer, as it does elsewhere.
        let empty = [IoSlice::new(&[])];
        let buffers = if buffers.is_empty() {
            &empty[..]
        } else {
            buffers
        };

        // SAFETY: All zeros is a valid `msghdr`: null pointers, zero lengths, and the padding that
        // some platforms have.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        if let Some(address) = &address {
            msg.msg_name = address.as_ptr().cast_mut().cast();
            msg.msg_namelen = address.len() as _;
        }
        // `IoSlice` has the layout of an `iovec` on unix.
        msg.msg_iov = buffers.as_ptr().cast_mut().cast();
        msg.msg_iovlen = buffers.len() as _;
        if !control.is_empty() {
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = control.len() as _;
        }

        let send = || {
            // SAFETY: `msg` points to `address`, `buffers` and `control`, which hold as many bytes
            // as it says and outlive the call, which only reads them, and the socket stays open for
            // as long as the call lasts.
            let sent = unsafe { libc::sendmsg(self.as_raw_fd(), &msg, control::SEND_FLAGS) };

            outcome(sent, has_bytes)
        };
        let sent = send();
        #[cfg(any(target_vendor = "apple", target_os = "netbsd"))]
        if !control.is_empty()
            && let Err(e) = &sent
            && self.lacks_room(e, control.len(), buffers.len())?
        {
            return self.wait_and_send(send);
        }

        sent
    }

    /// Sends `bytes`, with nothing along with them.
    fn send_bytes(self, bytes: &[u8]) -> io::Result<usize> {
        // SAFETY: `bytes` holds as many bytes as the call reads, and outlives the call, which only
        // reads them, and the socket stays open for as long as the call lasts.
        let sent = unsafe {
            libc::send(
                self.as_raw_fd(),
                bytes.as_ptr().cast(),
                bytes.len(),
                control::SEND_FLAGS,
            )
        };

        outcome(sent, !bytes.is_empty())
    }
}

/// The number of bytes that a send sent, from `sent`, what its call returned, or the error of the
/// call, or a [`io::ErrorKind::WriteZero`] error if it sent none of the bytes, where it had any.
fn outcome(sent: libc::ssize_t, has_bytes: bool) -> io::Result<usize> {
    let Ok(sent) = usize::try_from(sent) else {
        return Err(io::Error::last_os_error());
    };
    if sent == 0 && has_bytes {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "the socket took none of the bytes",
        ));
    }

    Ok(sent)
}
