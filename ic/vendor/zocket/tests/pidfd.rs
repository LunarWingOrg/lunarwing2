//! On Linux, the file descriptor of the process of the sender, which the kernel passes along to a
//! socket that asks for it, is closed, rather than left open.
//!
//! The test counts the file descriptors that its process has open, so it is the only one of its
//! binary: no other test opens one meanwhile.

#![cfg(target_os = "linux")]

use std::os::{
    fd::{AsFd, AsRawFd},
    unix::net::UnixStream,
};

use zocket::{Message, Socket};

#[test]
fn the_pidfd_of_the_sender_is_closed() {
    let (client, server) = UnixStream::pair().unwrap();
    let on: libc::c_int = 1;
    // SAFETY: `on` holds the `c_int` that the call reads, and `server` stays open for as long as
    // the call lasts.
    let ret = unsafe {
        libc::setsockopt(
            server.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSPIDFD,
            std::ptr::from_ref(&on).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if ret != 0 {
        // Linux before 6.5 has no such option, and passes no such file descriptor.
        let e = std::io::Error::last_os_error();
        assert_eq!(e.raw_os_error(), Some(libc::ENOPROTOOPT), "{e}");

        return;
    }
    let (pipe, _) = std::io::pipe().unwrap();
    Socket::new(&client)
        .send(&Message::new(b"hello").with_fds(&[pipe.as_fd()]))
        .unwrap();

    let before = open_fds();
    let mut buffer = [0; 16];
    let received = Socket::new(&server).recv(&mut buffer).unwrap();

    assert_eq!(received.bytes().len(), 5);
    assert!(!received.is_control_truncated());
    assert_eq!(received.fds().len(), 1);
    assert_eq!(open_fds(), before + 1);
}

/// How many file descriptors the process has open.
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}
