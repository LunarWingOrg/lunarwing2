//! A read without file descriptors leaves none of those that came along open, whatever the kernel
//! does with those that a read has no room for.
//!
//! The test counts the file descriptors that its process has open, so it is the only one of its
//! binary: no other test opens one meanwhile.

#![cfg(unix)]

use std::os::{fd::AsFd, unix::net::UnixStream};

use zocket::{Message, Socket};

#[test]
fn a_read_without_file_descriptors_leaves_none_open() {
    let (client, server) = UnixStream::pair().unwrap();
    let server = Socket::new(server);
    let (pipe, _) = std::io::pipe().unwrap();
    let mut buffer = [0; 16];

    let _ = send_and_read(&client, &server, &pipe, &mut buffer);
    // On Linux, the kernel puts file descriptors in the room that a read has for the credentials of
    // the sender, but where the socket asks for those.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        server.set_pass_credentials(true).unwrap();
        let received = send_and_read(&client, &server, &pipe, &mut buffer);
        assert!(received.credentials().is_some());
    }
}

/// Sends bytes from `client` to `server` along with file descriptors of `fd`, and reads them into
/// `buffer` without the file descriptors.
fn send_and_read<'a>(
    client: &UnixStream,
    server: &Socket<UnixStream>,
    fd: &impl AsFd,
    buffer: &'a mut [u8],
) -> Message<'a> {
    Socket::new(client)
        .send(&Message::new(b"hello").with_fds(&[fd.as_fd(); 8]))
        .unwrap();

    let before = open_fds();
    let received = server.recv_without_fds(buffer).unwrap();

    assert_eq!(open_fds(), before);
    assert_eq!(received.bytes().len(), 5);
    assert!(received.fds().is_empty());
    assert!(received.is_control_truncated());

    received
}

/// How many file descriptors the process has open, among the first few thousand.
fn open_fds() -> usize {
    (0..4096)
        // SAFETY: The call reads the flags of the file descriptor alone, and fails if it is not
        // open.
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1)
        .count()
}
