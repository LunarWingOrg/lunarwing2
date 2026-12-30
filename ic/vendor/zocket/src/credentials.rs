//! The credentials that go along with messages on Linux and Android.

use crate::{Gid, Pid, Uid};

/// The credentials of a process, as they go along with a message over a unix socket on Linux and
/// Android: see [`Message::credentials`](crate::Message::credentials) and
/// [`Message::with_credentials`](crate::Message::with_credentials).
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

impl Credentials {
    /// The credentials `ucred`, as the kernel tells them.
    pub(crate) fn from_ucred(ucred: libc::ucred) -> Self {
        Self {
            pid: Pid::from_pid_t(ucred.pid),
            uid: Uid::from_raw(ucred.uid),
            gid: Gid::from_raw(ucred.gid),
        }
    }

    /// The credentials, as the kernel takes them, or `None` if they have no process ID.
    pub(crate) fn to_ucred(self) -> Option<libc::ucred> {
        Some(libc::ucred {
            // A `pid_t` holds any `Pid`.
            pid: self.pid?.as_raw() as libc::pid_t,
            uid: self.uid.as_raw(),
            gid: self.gid.as_raw(),
        })
    }
}
