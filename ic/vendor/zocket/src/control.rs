//! Control messages, as `recvmsg(2)` and `sendmsg(2)` take them: those that go along with a send,
//! those that came along with a read, and the room for them.

use std::{
    io,
    mem::MaybeUninit,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    ptr,
};

use libc::{c_int, c_uint, cmsghdr};

#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::Credentials;
use crate::Message;

/// The control messages that go along with a send.
pub(crate) struct Outgoing {
    buffer: Buffer<SEND_SPACE>,
    len: usize,
}

impl Outgoing {
    /// No control messages.
    pub(crate) fn new() -> Self {
        Self {
            buffer: Buffer::new(),
            len: 0,
        }
    }

    /// Adds the message of `fds`, if there are any.
    ///
    /// # Errors
    ///
    /// An [`io::ErrorKind::InvalidInput`] error if `fds` are more than [`Message::MAX_FDS`].
    pub(crate) fn push_fds(&mut self, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        if fds.len() > Message::MAX_FDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "more file descriptors than a read has room for",
            ));
        }
        if !fds.is_empty() {
            // A `BorrowedFd` has the representation of a file descriptor, a `c_int`.
            self.push(libc::SCM_RIGHTS, fds);
        }

        Ok(())
    }

    /// Adds the message of `credentials`.
    ///
    /// # Errors
    ///
    /// An [`io::ErrorKind::InvalidInput`] error if `credentials` have no process ID. The kernel
    /// takes none without one.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn push_credentials(&mut self, credentials: Credentials) -> io::Result<()> {
        let Some(ucred) = credentials.to_ucred() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "credentials without a process ID can't go along with a message",
            ));
        };
        self.push(libc::SCM_CREDENTIALS, &[ucred]);

        Ok(())
    }

    /// Adds the message that the kernel fills in with the credentials of the process.
    ///
    /// # Errors
    ///
    /// On DragonFly, an [`io::ErrorKind::InvalidInput`] error if there is another message already.
    /// The kernel takes only the first, and drops the rest without an error.
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    pub(crate) fn push_own_credentials(&mut self) -> io::Result<()> {
        if cfg!(target_os = "dragonfly") && self.len > 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "DragonFly passes no credentials along with file descriptors",
            ));
        }
        // FreeBSD ignores the payload and makes one of its own, but DragonFly writes the
        // credentials over it, so it has to have room for them, as libdbus gives it.
        self.push(libc::SCM_CREDS, &[0_u8; size_of::<libc::cmsgcred>()]);

        Ok(())
    }

    /// How many bytes the messages take.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Whether there are no messages.
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The start of the messages, aligned as their headers are.
    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        self.buffer.as_mut_ptr()
    }

    /// Adds the message of type `kind` whose payload is the bytes of `payload`.
    ///
    /// # Panics
    ///
    /// If the buffer has no room left for it.
    fn push<T>(&mut self, kind: c_int, payload: &[T])
    where
        T: Copy,
    {
        let size = size_of_val(payload);
        assert!(size <= SEND_SPACE);
        let space = space(size);
        assert!(space <= SEND_SPACE - self.len);

        // SAFETY: The buffer has room for `space` more bytes after the first `self.len`, as checked
        // above.
        let start = unsafe { self.buffer.as_mut_ptr().add(self.len) };
        // SAFETY: As above. The zeroes are the padding of the message.
        unsafe { ptr::write_bytes(start, 0, space) };
        let header = start.cast::<cmsghdr>();
        // SAFETY: `header` points to room for a header, aligned as one: the buffer is, and the
        // messages before this one end where the next header goes. The fields are written one by
        // one, as some platforms pad the header with private fields.
        let data = unsafe {
            (*header).cmsg_len = libc::CMSG_LEN(size as c_uint) as _;
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = kind;

            libc::CMSG_DATA(header)
        };
        // SAFETY: The message has room for the `size` bytes of its payload. They don't overlap
        // those of `payload`, as `self` borrows the buffer mutably.
        unsafe { ptr::copy_nonoverlapping(payload.as_ptr().cast(), data, size) };
        self.len += space;
    }
}

/// The control messages that came along with a read.
#[derive(Debug, Default)]
pub(crate) struct Incoming {
    /// The file descriptors, in the order that they were sent, up to the first that is missing.
    pub(crate) fds: Vec<OwnedFd>,
    /// Whether the kernel dropped some of the file descriptors, as it tells in a slot of one.
    pub(crate) dropped: bool,
    /// The credentials of the sender.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) credentials: Option<Credentials>,
}

impl Incoming {
    /// Reads the control messages that a read wrote to the buffer that `msg` points to, and takes
    /// ownership of the file descriptors among them.
    ///
    /// The file descriptors that come after one that the kernel dropped are closed, as are those of
    /// the process of the sender.
    ///
    /// # Safety
    ///
    /// `msg` has to be what `recvmsg(2)` returned, with `msg_control` pointing to the control
    /// messages that it wrote, `msg_controllen` bytes, and the file descriptors in them owned by
    /// nothing else.
    pub(crate) unsafe fn read(msg: &libc::msghdr) -> Self {
        let mut incoming = Self::default();
        let start = msg.msg_control.cast::<u8>();
        // The length is a `usize` on some platforms, and a `socklen_t` on others.
        #[allow(clippy::unnecessary_cast)]
        let end = start.wrapping_add(msg.msg_controllen as usize);

        // SAFETY: The caller makes sure that `msg` holds what the kernel wrote.
        let mut header = unsafe { libc::CMSG_FIRSTHDR(msg) };
        while !header.is_null() {
            // SAFETY: `CMSG_FIRSTHDR` and `CMSG_NXTHDR` return headers that lie within
            // `msg_controllen` bytes from `start`, which the kernel wrote.
            let (level, kind, len) = unsafe {
                (
                    (*header).cmsg_level,
                    (*header).cmsg_type,
                    (*header).cmsg_len as usize,
                )
            };
            // SAFETY: As above.
            let data = unsafe { libc::CMSG_DATA(header) }.cast_const();
            // The payload ends with the message, or with what the kernel wrote, if that ends
            // before: illumos and Solaris leave the length of a message as it was when they cut it
            // short.
            let message_end = header.cast::<u8>().wrapping_add(len);
            let payload_end = if (message_end as usize) < (end as usize) {
                message_end
            } else {
                end
            };
            let payload = (payload_end as usize).saturating_sub(data as usize);

            match (level, kind) {
                (libc::SOL_SOCKET, libc::SCM_RIGHTS) => {
                    for i in 0..payload / size_of::<c_int>() {
                        // SAFETY: The slot lies within the payload, which the kernel wrote.
                        let fd = unsafe { data.cast::<c_int>().add(i).read_unaligned() };
                        // SAFETY: The caller makes sure that the file descriptors that the kernel
                        // passed are owned by nothing else.
                        unsafe { incoming.take_fd(fd) };
                    }
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                (libc::SOL_SOCKET, libc::SCM_CREDENTIALS)
                    if payload >= size_of::<libc::ucred>() =>
                {
                    // SAFETY: The payload holds a `ucred`, which the kernel wrote.
                    let ucred = unsafe { data.cast::<libc::ucred>().read_unaligned() };
                    incoming.credentials = Some(Credentials::from_ucred(ucred));
                }
                // A file descriptor of the process, or of the thread, of the sender, which the
                // kernel passes along to a socket that asks for it, and which the crate hands out
                // no more than the rest of what it doesn't know.
                #[cfg(any(target_os = "linux", target_os = "android"))]
                (libc::SOL_SOCKET, SCM_PIDFD | SCM_PIDFD_THREAD)
                    if payload >= size_of::<c_int>() =>
                {
                    // SAFETY: The payload holds a `c_int`, which the kernel wrote.
                    let fd = unsafe { data.cast::<c_int>().read_unaligned() };
                    // The kernel puts an error, as a negative number, in place of a file descriptor
                    // that it can't make.
                    if fd >= 0 {
                        // SAFETY: The kernel opened `fd` for this process, and nothing else owns
                        // it.
                        let _ = unsafe { OwnedFd::from_raw_fd(fd) };
                    }
                }
                _ => (),
            }

            // SAFETY: As for `CMSG_FIRSTHDR` above.
            header = unsafe { libc::CMSG_NXTHDR(msg, header) };
        }

        incoming
    }

    /// Takes ownership of `fd`, the next file descriptor that the kernel passed in a slot.
    ///
    /// # Safety
    ///
    /// `fd` has to be open for this process and owned by nothing else, unless it is negative.
    unsafe fn take_fd(&mut self, fd: c_int) {
        // The kernel puts an error, as a negative number, in place of a file descriptor that a
        // security module refuses the process, for a socket that asks for that
        // (`SO_RIGHTS_NOTRUNC`), and passes on the rest.
        if fd < 0 {
            self.dropped = true;

            return;
        }
        // SAFETY: The caller makes sure that nothing else owns `fd`.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if self.dropped {
            // Those after one that is missing would take its place.
            return;
        }
        if RECV_FLAGS == 0 {
            // The platform can't receive `fd` close-on-exec, so this makes it so.
            //
            // SAFETY: `fd` is open, and the call changes its flags alone. It fails only for a file
            // descriptor that is not open, so there is no error to tell.
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        }

        self.fds.push(fd);
    }
}

/// Room for control messages, aligned as their headers are.
#[repr(C)]
pub(crate) union Buffer<const N: usize> {
    bytes: [MaybeUninit<u8>; N],
    _header: cmsghdr,
}

impl<const N: usize> Buffer<N> {
    pub(crate) fn new() -> Self {
        Self {
            bytes: [MaybeUninit::uninit(); N],
        }
    }

    /// The start of the room.
    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        ptr::from_mut(self).cast()
    }
}

/// The room for the control messages that a read without file descriptors takes: on Linux and
/// Android, that of the credentials of the sender alone, as the kernel closes the file descriptors
/// that a read has no room for, rather than give them to the process; elsewhere, that of a read
/// with them, as not every kernel closes those, and the read closes them itself.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const RECV_SPACE_WITHOUT_FDS: usize = CREDENTIALS_SPACE;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) const RECV_SPACE_WITHOUT_FDS: usize = RECV_SPACE;

/// The room for the control messages that a read takes: [`Message::MAX_FDS`] file descriptors and,
/// on Linux and Android, the credentials of the sender and file descriptors of its process and of
/// its thread, which the kernel passes along to a socket that asks for them.
pub(crate) const RECV_SPACE: usize =
    space(Message::MAX_FDS * size_of::<c_int>()) + RECV_EXTRA_SPACE;
#[cfg(any(target_os = "linux", target_os = "android"))]
const RECV_EXTRA_SPACE: usize = space(size_of::<libc::ucred>()) + 2 * space(size_of::<c_int>());
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const RECV_EXTRA_SPACE: usize = 0;

/// The room for the control messages that a send writes: [`Message::MAX_FDS`] file descriptors and
/// the credentials that go along on Linux, Android, FreeBSD and DragonFly.
const SEND_SPACE: usize = space(Message::MAX_FDS * size_of::<c_int>()) + CREDENTIALS_SPACE;
#[cfg(any(target_os = "linux", target_os = "android"))]
const CREDENTIALS_SPACE: usize = space(size_of::<libc::ucred>());
#[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
const CREDENTIALS_SPACE: usize = space(size_of::<libc::cmsgcred>());
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "dragonfly"
)))]
const CREDENTIALS_SPACE: usize = 0;

/// The room that a control message with `payload` bytes takes, up to the next one.
pub(crate) const fn space(payload: usize) -> usize {
    // SAFETY: `CMSG_SPACE` only computes a size. The payloads of the crate fit in a `c_uint`.
    unsafe { libc::CMSG_SPACE(payload as c_uint) as usize }
}

/// The flags of every read: the file descriptors that come along are close-on-exec, where the
/// platform can receive them so.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "emscripten",
    target_os = "l4re",
    target_os = "fuchsia",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "illumos",
    target_os = "hurd",
    target_os = "cygwin",
))]
pub(crate) const RECV_FLAGS: c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "emscripten",
    target_os = "l4re",
    target_os = "fuchsia",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "illumos",
    target_os = "hurd",
    target_os = "cygwin",
)))]
pub(crate) const RECV_FLAGS: c_int = 0;

/// The flags of every send: a write to a peer that has gone away is an error rather than a signal,
/// where the platform has the flag for that.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "emscripten",
    target_os = "l4re",
    target_os = "fuchsia",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "illumos",
    target_os = "solaris",
    target_os = "aix",
    target_os = "haiku",
    target_os = "hurd",
    target_os = "nto",
    target_os = "cygwin",
    target_os = "espidf",
    target_os = "horizon",
    target_os = "rtems",
))]
pub(crate) const SEND_FLAGS: c_int = libc::MSG_NOSIGNAL;
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "emscripten",
    target_os = "l4re",
    target_os = "fuchsia",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "illumos",
    target_os = "solaris",
    target_os = "aix",
    target_os = "haiku",
    target_os = "hurd",
    target_os = "nto",
    target_os = "cygwin",
    target_os = "espidf",
    target_os = "horizon",
    target_os = "rtems",
)))]
pub(crate) const SEND_FLAGS: c_int = 0;

/// The type of the control message of a file descriptor of the process of the sender, which Linux
/// passes along to a socket with `SO_PASSPIDFD` set, from 6.5 on (`include/linux/socket.h` of the
/// kernel's sources), and which libc doesn't have.
#[cfg(any(target_os = "linux", target_os = "android"))]
const SCM_PIDFD: c_int = 4;
/// The type of the control message of a file descriptor of the thread of the sender, which Linux
/// passes along to a socket with `SO_PASSPIDFD_THREAD` set, from the release after 7.3 on
/// (`include/linux/socket.h` of the kernel's sources), and which libc doesn't have.
#[cfg(any(target_os = "linux", target_os = "android"))]
const SCM_PIDFD_THREAD: c_int = 5;

#[cfg(all(test, any(target_os = "freebsd", target_os = "dragonfly")))]
impl crate::Socket<BorrowedFd<'_>> {
    /// Reads a byte, for a test. The output is the credentials that came along with it
    /// (`SCM_CREDS`), if any. The reads of the crate hand out none on these platforms.
    pub(crate) fn recv_credentials(self) -> Option<libc::cmsgcred> {
        let mut byte = [0];
        let mut iov = io::IoSliceMut::new(&mut byte);
        let mut control = Buffer::<SEND_SPACE>::new();
        // SAFETY: All zeros is a valid `msghdr`: null pointers, zero lengths, and padding.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        // `IoSliceMut` has the layout of an `iovec` on unix.
        msg.msg_iov = ptr::from_mut(&mut iov).cast();
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = SEND_SPACE as _;

        // SAFETY: `msg` points to `iov`, which points to `byte`, and to `control`, each with room
        // for as many bytes as it says, all of which outlive the call, and the socket stays open
        // for as long as the call lasts.
        let len = unsafe { libc::recvmsg(self.as_raw_fd(), &mut msg, RECV_FLAGS) };
        assert_eq!(len, 1, "{}", io::Error::last_os_error());
        // Closes the file descriptors that came along.
        //
        // SAFETY: `msg` is what the call returned, and nothing owns the file descriptors yet.
        let _ = unsafe { Incoming::read(&msg) };

        // SAFETY: `msg` holds what the kernel wrote.
        let mut header = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        while !header.is_null() {
            // SAFETY: The header lies within what the kernel wrote.
            if unsafe { (*header).cmsg_type } == libc::SCM_CREDS {
                // SAFETY: The payload is a `cmsgcred`, which the kernel wrote.
                return Some(unsafe {
                    libc::CMSG_DATA(header)
                        .cast::<libc::cmsgcred>()
                        .read_unaligned()
                });
            }
            // SAFETY: As for `CMSG_FIRSTHDR` above.
            header = unsafe { libc::CMSG_NXTHDR(&msg, header) };
        }

        None
    }
}
