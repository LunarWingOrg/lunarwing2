//! Connecting a stream socket through the C library.

use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use super::Connection;
#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
use crate::Socket;
use crate::address::Address;

/// A stream socket that is yet to be connected.
pub(super) struct StreamSocket(OwnedFd);

impl StreamSocket {
    /// A new stream socket of `family`. It is non-blocking, and close-on-exec where the platform
    /// runs programs. It has `SO_NOSIGPIPE` set where std sets it on the sockets that it makes.
    pub(super) fn new(family: libc::c_int) -> io::Result<Self> {
        // SAFETY: The call has no preconditions.
        let fd = unsafe { libc::socket(family, libc::SOCK_STREAM | TYPE_FLAGS, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The call opened `fd` for this process, and nothing else owns it.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        if TYPE_FLAGS == 0 {
            // WASI runs no programs, so nothing is to be closed on their start there.
            #[cfg(unix)]
            {
                // SAFETY: `socket` is open, and the call changes its flags alone, of which a new
                // socket has none to keep.
                let ret =
                    unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
                if ret < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            // SAFETY: `socket` is open, and the call only reads the flags of its status.
            let flags = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFL) };
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `socket` is open, and the call sets the flags of its status that it had, and
            // `O_NONBLOCK`.
            let ret =
                unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
            if ret < 0 {
                return Err(io::Error::last_os_error());
            }
        }

        #[cfg(any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            let on: libc::c_int = 1;
            // SAFETY: The option is a `c_int`.
            unsafe { Socket::new(&socket).set_option(libc::SOL_SOCKET, libc::SO_NOSIGPIPE, &on) }?;
        }

        Ok(Self(socket))
    }

    /// Starts to connect the socket to `address`, an address of its family.
    pub(super) fn connect<A, S>(self, address: &Address<A>) -> io::Result<Connection<S>>
    where
        S: From<OwnedFd>,
    {
        // SAFETY: `address` holds as many bytes as the call reads, and the socket stays open for as
        // long as the call lasts.
        let ret = unsafe {
            libc::connect(
                self.0.as_raw_fd(),
                address.as_ptr().cast(),
                address.len() as libc::socklen_t,
            )
        };
        let under_way = ret != 0;
        if under_way {
            let error = io::Error::last_os_error();
            // A call that failed with `EINPROGRESS` left the connection under way, for the caller
            // to wait out on the socket.
            if error.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(error);
            }
        }

        Ok(Connection {
            stream: S::from(self.0),
            under_way,
        })
    }
}

/// The flags of the type of a socket that make it non-blocking and close-on-exec as it is made, on
/// the platforms where std makes its sockets close-on-exec so and libc has both flags.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "illumos",
    target_os = "solaris",
    target_os = "hurd",
    target_os = "cygwin",
))]
const TYPE_FLAGS: libc::c_int = libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
/// None elsewhere, where the socket is made close-on-exec and non-blocking once it is made.
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "illumos",
    target_os = "solaris",
    target_os = "hurd",
    target_os = "cygwin",
)))]
const TYPE_FLAGS: libc::c_int = 0;
