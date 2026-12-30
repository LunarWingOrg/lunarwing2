//! The credentials of the peer of a socket.

#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;

use crate::{Gid, Pid, Uid};

/// The credentials of the peer of a unix socket: see
/// [`Socket::peer_credentials`](crate::Socket::peer_credentials).
#[derive(Debug)]
#[non_exhaustive]
pub struct PeerCredentials {
    /// The effective ID of the user.
    pub uid: Uid,
    /// The effective ID of the group.
    pub gid: Gid,
    /// The ID of the process, where the platform tells it, and the process has one in the PID
    /// namespace of the caller. Apple's platforms tell it only until the peer closes its end.
    pub pid: Option<Pid>,
    /// A file descriptor of the process (a pidfd), from Linux 6.5 on, where the kernel has one to
    /// give: before Linux 6.16, it has none for a process that has exited.
    ///
    /// It refers to the process for as long as it is open, whereas its ID may name another process
    /// once it has exited.
    ///
    /// This field is only available on Linux.
    #[cfg(target_os = "linux")]
    pub pidfd: Option<OwnedFd>,
    /// The supplementary groups of the process, from Linux 4.13 on.
    ///
    /// This field is only available on Linux.
    #[cfg(target_os = "linux")]
    pub groups: Option<Vec<Gid>>,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    #[cfg(target_os = "linux")]
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::{io, os::fd::BorrowedFd};

    use crate::{Gid, PeerCredentials, Pid, Socket, SocketType, Uid};

    impl PeerCredentials {
        /// The credentials of the peer of `socket`.
        pub(crate) fn of(socket: Socket<BorrowedFd<'_>>) -> io::Result<Self> {
            // SAFETY: The option is a `ucred`, a struct of integers.
            let ucred: libc::ucred = unsafe { socket.option(libc::SOL_SOCKET, libc::SO_PEERCRED) }?;
            // Where the socket holds no credentials of a peer, the kernel tells a user ID of -1,
            // which no process has, rather than fail.
            if ucred.uid == libc::uid_t::MAX {
                return Err(socket.no_peer());
            }

            Ok(Self {
                uid: Uid::from_raw(ucred.uid),
                gid: Gid::from_raw(ucred.gid),
                pid: Pid::from_pid_t(ucred.pid),
                #[cfg(target_os = "linux")]
                pidfd: socket.peer_pidfd()?,
                #[cfg(target_os = "linux")]
                groups: socket.peer_groups()?,
            })
        }
    }

    impl Socket<BorrowedFd<'_>> {
        /// The error for a socket that holds no credentials of a peer, as FreeBSD's `getpeereid(3)`
        /// has it: `ENOTCONN` for a socket that connects to its peer, such as a stream socket,
        /// which isn't connected then, and `EINVAL` for a socket of datagrams.
        fn no_peer(self) -> io::Error {
            let errno = match self.socket_type().ok() {
                Some(SocketType::STREAM | SocketType::SEQPACKET) => libc::ENOTCONN,
                _ => libc::EINVAL,
            };

            io::Error::from_raw_os_error(errno)
        }

        /// A file descriptor of the process of the peer, from `SO_PEERPIDFD`.
        #[cfg(target_os = "linux")]
        fn peer_pidfd(self) -> io::Result<Option<OwnedFd>> {
            // SAFETY: The option is a `c_int`.
            match unsafe { self.option::<libc::c_int>(libc::SOL_SOCKET, libc::SO_PEERPIDFD) } {
                // SAFETY: The kernel opened `pidfd` for this process, close-on-exec, and nothing
                // else owns it.
                Ok(pidfd) if pidfd >= 0 => Ok(Some(unsafe { OwnedFd::from_raw_fd(pidfd) })),
                Ok(_) => Ok(None),
                // The kernel may have no file descriptor to give, which leaves it out: one older
                // than 6.5 has no such option (ENOPROTOOPT), and one older than 6.16 has none for a
                // process that has exited (EINVAL or ESRCH).
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENOPROTOOPT | libc::EINVAL | libc::ESRCH)
                    ) =>
                {
                    Ok(None)
                }
                Err(e) => Err(e),
            }
        }

        /// The supplementary groups of the process of the peer, from `SO_PEERGROUPS`: none if the
        /// kernel is older than 4.13, which has no such option.
        ///
        /// The kernel writes them to a buffer on the stack, from where they are copied to a vector
        /// of their size: the lookup allocates once, and not at all for a peer with no
        /// supplementary groups. Only a peer with more groups than the buffer holds gets a buffer
        /// on the heap.
        #[cfg(target_os = "linux")]
        fn peer_groups(self) -> io::Result<Option<Vec<Gid>>> {
            let mut buffer = [0; STACK_GROUPS];
            let count = match self.read_peer_groups(&mut buffer) {
                Ok(count) => count,
                Err(e) if e.raw_os_error() == Some(libc::ENOPROTOOPT) => return Ok(None),
                Err(e) => return Err(e),
            };
            if count > buffer.len() {
                return self.peer_groups_on_heap(count).map(Some);
            }

            Ok(Some(
                buffer[..count].iter().copied().map(Gid::from_raw).collect(),
            ))
        }

        /// The supplementary groups of the process of the peer, read into a buffer on the heap with
        /// room for `count` groups, which grows until they all fit.
        #[cfg(target_os = "linux")]
        fn peer_groups_on_heap(self, count: usize) -> io::Result<Vec<Gid>> {
            let mut groups = vec![0; count];
            loop {
                let count = self.read_peer_groups(&mut groups)?;
                if count <= groups.len() {
                    groups.truncate(count);

                    return Ok(groups.into_iter().map(Gid::from_raw).collect());
                }
                groups.resize(count, 0);
            }
        }

        /// Reads the supplementary groups of the peer into `groups`: how many groups the peer has.
        /// If `groups` has no room for them all, it reads none of them, and the count is larger
        /// than the room.
        #[cfg(target_os = "linux")]
        fn read_peer_groups(self, groups: &mut [libc::gid_t]) -> io::Result<usize> {
            let room = size_of_val(groups);
            let mut len = libc::socklen_t::try_from(room).unwrap_or(libc::socklen_t::MAX);
            // SAFETY: `groups` has room for the `len` bytes that the call writes at most, and the
            // socket stays open for as long as the call lasts.
            let ret = unsafe {
                libc::getsockopt(
                    self.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERGROUPS,
                    groups.as_mut_ptr().cast(),
                    &mut len,
                )
            };
            // The kernel tells the size of the groups, whether they fit or not.
            let count = usize::try_from(len).unwrap_or(usize::MAX) / size_of::<libc::gid_t>();
            if ret == 0 {
                return Ok(count);
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::ERANGE) if count > groups.len() => Ok(count),
                _ => Err(e),
            }
        }
    }

    /// How many groups the buffer on the stack that [`Socket::peer_groups`] reads them into has
    /// room for.
    ///
    /// Linux allows a process up to `NGROUPS_MAX` groups, 65536, but most users are in a few, and a
    /// buffer for 128 takes 512 bytes.
    #[cfg(target_os = "linux")]
    const STACK_GROUPS: usize = 128;

    #[cfg(all(test, target_os = "linux"))]
    mod tests {
        use std::{
            os::{fd::AsFd, unix::net::UnixStream},
            sync::mpsc,
            thread,
            time::Duration,
        };

        use crate::Socket;

        /// The lookup of the groups of a peer on the heap reads them all, as the one on the stack
        /// does, whatever room its buffer has at first: with too little, it grows the buffer to fit
        /// them, rather than ask for them again and again with the same buffer.
        ///
        /// The lookup starts with room for each number of groups from none to one more than the
        /// peer has. The peer of a socket of a pair is this process, which made the pair, so where
        /// this process has two groups or more, as the user that CI runs the tests as has, some of
        /// the lookups grow their buffer.
        #[test]
        fn the_buffer_of_the_groups_grows_to_fit_them_all() {
            let (socket, _peer) = UnixStream::pair().unwrap();
            let groups = Socket::new(socket.as_fd()).peer_groups().unwrap().unwrap();
            let rooms = 0..=groups.len() + 1;
            let (sender, receiver) = mpsc::channel();
            // The lookups run on a thread of their own, so that one that never ends fails the test.
            thread::spawn({
                let rooms = rooms.clone();
                move || {
                    for room in rooms {
                        let socket = Socket::new(socket.as_fd());
                        let found = socket.peer_groups_on_heap(room).unwrap();
                        sender.send(found).unwrap();
                    }
                }
            });

            for room in rooms {
                let found = receiver
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap_or_else(|_| panic!("the lookup with room for {room} never ended"));
                assert_eq!(
                    found, groups,
                    "the groups found with room for {room} at first"
                );
            }
        }
    }
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
))]
mod imp {
    use std::{
        io,
        os::fd::{AsRawFd, BorrowedFd},
    };

    use crate::{Gid, PeerCredentials, Pid, Socket, Uid};

    impl PeerCredentials {
        /// The credentials of the peer of `socket`.
        pub(crate) fn of(socket: Socket<BorrowedFd<'_>>) -> io::Result<Self> {
            let (uid, gid) = socket.peer_ids()?;

            Ok(Self {
                uid,
                gid,
                pid: socket.peer_pid()?,
            })
        }
    }

    impl Socket<BorrowedFd<'_>> {
        /// The effective IDs of the user and of the group of the peer, from `getpeereid(3)`.
        fn peer_ids(self) -> io::Result<(Uid, Gid)> {
            let (mut uid, mut gid) = (0, 0);
            // SAFETY: `uid` and `gid` are valid for the writes of the call, and the socket stays
            // open for as long as it lasts.
            let ret = unsafe { libc::getpeereid(self.as_raw_fd(), &mut uid, &mut gid) };
            if ret < 0 {
                return Err(io::Error::last_os_error());
            }

            Ok((Uid::from_raw(uid), Gid::from_raw(gid)))
        }

        /// The ID of the process of the peer, where the platform tells it.
        #[cfg(target_vendor = "apple")]
        fn peer_pid(self) -> io::Result<Option<Pid>> {
            // SAFETY: The option is a `pid_t`.
            match unsafe { self.option(libc::SOL_LOCAL, libc::LOCAL_PEERPID) } {
                Ok(pid) => Ok(Pid::from_pid_t(pid)),
                // The socket tells the process of its peer only while it is connected to it,
                // whereas `getpeereid(3)` tells the user and the group from what the socket kept of
                // them.
                Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => Ok(None),
                Err(e) => Err(e),
            }
        }

        #[cfg(target_os = "freebsd")]
        fn peer_pid(self) -> io::Result<Option<Pid>> {
            // SAFETY: The option is an `xucred`, a struct of integers and of a union of an integer
            // and a pointer, which is never read as one.
            let xucred: libc::xucred =
                unsafe { self.option(libc::SOL_LOCAL, libc::LOCAL_PEERCRED) }?;
            if xucred.cr_version != libc::XUCRED_VERSION {
                return Ok(None);
            }
            // FreeBSD 13 holds the process ID where it held nothing before, which it zeroed.
            // SAFETY: Any bytes make a valid `pid_t`.
            let pid = unsafe { xucred.cr_pid__c_anonymous_union.cr_pid };

            Ok(Pid::from_pid_t(pid))
        }

        #[cfg(target_os = "dragonfly")]
        fn peer_pid(self) -> io::Result<Option<Pid>> {
            // DragonFly tells no process ID of the peer of a socket.
            Ok(None)
        }

        #[cfg(target_os = "netbsd")]
        fn peer_pid(self) -> io::Result<Option<Pid>> {
            // NetBSD has no name for the level of the options of unix sockets, which is 0.
            // SAFETY: The option is an `unpcbid`, a struct of integers.
            let unpcbid: libc::unpcbid = unsafe { self.option(0, libc::LOCAL_PEEREID) }?;

            Ok(Pid::from_pid_t(unpcbid.unp_pid))
        }

        #[cfg(target_os = "openbsd")]
        fn peer_pid(self) -> io::Result<Option<Pid>> {
            // SAFETY: The option is a `sockpeercred`, a struct of integers.
            let cred: libc::sockpeercred =
                unsafe { self.option(libc::SOL_SOCKET, libc::SO_PEERCRED) }?;

            Ok(Pid::from_pid_t(cred.pid))
        }
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
)))]
mod imp {
    use std::{io, os::fd::BorrowedFd};

    use crate::{PeerCredentials, Socket};

    impl PeerCredentials {
        /// The error of a platform that tells no credentials of a peer.
        pub(crate) fn of(_socket: Socket<BorrowedFd<'_>>) -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the platform tells no credentials of the peer of a socket",
            ))
        }
    }

    #[cfg(test)]
    mod tests {
        use std::{io, os::unix::net::UnixStream};

        use crate::Socket;

        /// Where the platform tells no credentials of the peer of a socket, the call fails, with
        /// an error that says so, even for a socket of a pair, which has a peer.
        #[test]
        fn credentials_of_a_peer_are_unsupported() {
            let (socket, _peer) = UnixStream::pair().unwrap();

            let e = Socket::new(&socket).peer_credentials().unwrap_err();

            assert_eq!(e.kind(), io::ErrorKind::Unsupported, "{e}");
        }
    }
}
