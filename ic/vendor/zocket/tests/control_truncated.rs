//! A read of file descriptors that the process may not open, as it has as many open as its limit
//! allows.
//!
//! The test lowers the limit of open file descriptors of its process, so it is the only one of its
//! binary: no other test opens a file descriptor meanwhile.

#![cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd"
))]

use std::{
    fs::File,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
};

use zocket::{Message, Socket};

/// The kernel drops the file descriptors that the process may not open: Linux those beyond the
/// limit, and passes the rest, along with the bytes, and the others all of them, failing the read,
/// whose bytes the next read takes. Either way, the message queued after it comes as it was sent,
/// with its own file descriptors alone.
#[test]
fn file_descriptors_beyond_the_limit_are_dropped() {
    let (client, server) = UnixStream::pair().unwrap();
    let server = Socket::new(server);
    let pipes: Vec<OwnedFd> = (0..3).map(|_| pipe()).collect();
    let fds: Vec<_> = pipes.iter().map(AsFd::as_fd).collect();
    Socket::new(&client)
        .send(&Message::new(b"hello").with_fds(&fds))
        .unwrap();
    // A message sent before the first is read, as one of a protocol that pipelines its messages is.
    let next = pipe();
    Socket::new(&client)
        .send(&Message::new(b"world").with_fds(&[next.as_fd()]))
        .unwrap();

    let mut buffer = [0; 16];
    let received = {
        // The process may open one more file descriptor, the lowest that is free, so the kernel can
        // give it one of the three that came along.
        let _limit = Limit::lower_to(lowest_free_fd() + 1);

        server.recv(&mut buffer)
    };

    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let received = received.unwrap();
        assert_eq!(&*received.bytes(), b"hello");
        assert!(received.is_control_truncated());
        let inodes: Vec<_> = received.fds().iter().map(inode).collect();
        assert_eq!(inodes, [inode(&pipes[0])]);
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let e = received.unwrap_err();
        // Apple's platforms fail with `EMSGSIZE` where the table of the open files of the process
        // has no room for them all, and with `EMFILE` where it has room beyond the limit, which
        // the test lowered.
        #[cfg(target_vendor = "apple")]
        assert!(
            matches!(e.raw_os_error(), Some(libc::EMSGSIZE | libc::EMFILE)),
            "{e}"
        );
        #[cfg(target_os = "freebsd")]
        assert_eq!(e.raw_os_error(), Some(libc::EMFILE), "{e}");

        let received = server.recv(&mut buffer).unwrap();
        assert_eq!(&*received.bytes(), b"hello");
        assert!(received.fds().is_empty());
        assert!(!received.is_control_truncated());
    }

    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"world");
    assert!(!received.is_control_truncated());
    let inodes: Vec<_> = received.fds().iter().map(inode).collect();
    assert_eq!(inodes, [inode(&next)]);
}

/// The limit of open file descriptors of the process, lowered until it is dropped.
struct Limit(libc::rlimit);

impl Limit {
    fn lower_to(limit: usize) -> Self {
        let mut old = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `old` is valid for the write of the call.
        let ret = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut old) };
        assert_eq!(ret, 0, "{}", std::io::Error::last_os_error());
        let new = libc::rlimit {
            rlim_cur: limit as libc::rlim_t,
            rlim_max: old.rlim_max,
        };
        // SAFETY: `new` is valid for the read of the call.
        let ret = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &new) };
        assert_eq!(ret, 0, "{}", std::io::Error::last_os_error());

        Self(old)
    }
}

impl Drop for Limit {
    fn drop(&mut self) {
        // SAFETY: The limit is valid for the read of the call.
        let ret = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &self.0) };
        assert_eq!(ret, 0, "{}", std::io::Error::last_os_error());
    }
}

/// The lowest file descriptor that is free, which the next one that the process opens takes.
fn lowest_free_fd() -> usize {
    let file = File::open("/dev/null").unwrap();

    usize::try_from(file.as_raw_fd()).unwrap()
}

/// The read end of a new pipe.
fn pipe() -> OwnedFd {
    std::io::pipe().unwrap().0.into()
}

/// The inode of the file that `fd` is open on.
fn inode(fd: &impl AsFd) -> u64 {
    use std::os::unix::fs::MetadataExt;

    File::from(fd.as_fd().try_clone_to_owned().unwrap())
        .metadata()
        .unwrap()
        .ino()
}
