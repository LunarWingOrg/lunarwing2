//! The credentials that go along with messages on Linux and Android.

use std::{io, os::fd::AsFd};

use crate::{Gid, Pid, Uid, options::setsockopt};

/// The credentials of a process, as they go along with a message over a unix socket on Linux and
/// Android: see [`Received::credentials`](crate::Received::credentials) and
/// [`sendmsg_with_credentials`](crate::sendmsg_with_credentials).
///
/// This type is only available on Linux and Android.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Credentials {
    /// The ID of the process, if it has one in the PID namespace of the receiver.
    pub pid: Option<Pid>,
    /// The ID of the user.
    pub uid: Uid,
    /// The ID of the group.
    pub gid: Gid,
}

/// Sets whether the unix socket `socket` receives the credentials of the process that sent each
/// message that it reads, which [`recvmsg`](crate::recvmsg) hands out as
/// [`Received::credentials`](crate::Received::credentials) (`SO_PASSCRED`).
///
/// This function is only available on Linux and Android.
///
/// # Errors
///
/// The error of the call, such as when `socket` is not a socket.
pub fn set_pass_credentials(socket: impl AsFd, pass: bool) -> io::Result<()> {
    let value = libc::c_int::from(pass);
    // SAFETY: The option is a `c_int`.
    unsafe { setsockopt(socket.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, &value) }
}
