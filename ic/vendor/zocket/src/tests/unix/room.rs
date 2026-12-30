//! Sends of file descriptors over a socket that has no room for them.

use std::{
    io::{self, IoSlice, Read, Write},
    net::Shutdown,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};

use super::{pipe, send};
#[cfg(any(target_vendor = "apple", target_os = "netbsd"))]
use crate::control;
use crate::{Message, Socket};

/// A send waits until the peer has read. On a non-blocking socket, it fails with `WouldBlock`.
#[test]
fn a_send_waits_for_the_peer_to_read() {
    let (client, mut server, len) = full();
    let fd = pipe();
    let send_fd = || send(&client, b"y", &[fd.as_fd()]);

    assert_eq!(send_fd().unwrap_err().kind(), io::ErrorKind::WouldBlock);

    client.set_nonblocking(false).unwrap();
    thread::scope(|scope| {
        let sent = scope.spawn(send_fd);
        // The send has the time to find the socket full.
        thread::sleep(Duration::from_millis(50));
        assert!(!sent.is_finished());
        server.read_exact(&mut vec![0; len]).unwrap();
        assert_eq!(sent.join().unwrap().unwrap(), 1);
    });
    let mut buffer = [0; 1];
    let received = Socket::new(&server).recv(&mut buffer).unwrap();
    assert_eq!(received.fds().len(), 1);
}

/// A send goes on once the peer has read, however small the receive buffer of the peer is.
#[test]
fn a_send_waits_for_a_peer_with_a_small_receive_buffer() {
    let (client, server) = UnixStream::pair().unwrap();
    set_option(&server, libc::SO_RCVBUF, 1024);
    let len = fill(&client);
    client.set_nonblocking(false).unwrap();
    // Bound the wait, so that a stuck send fails the test.
    client
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    thread::scope(|scope| {
        let sent = scope.spawn(|| send(&client, b"y", &[pipe().as_fd()]));
        thread::sleep(Duration::from_millis(50));
        (&server).read_exact(&mut vec![0; len]).unwrap();
        assert_eq!(sent.join().unwrap().unwrap(), 1);
    });
}

/// A send doesn't wait any longer than the write timeout of its socket.
#[test]
fn a_send_waits_until_the_write_timeout() {
    let (client, _server, _) = full();
    client.set_nonblocking(false).unwrap();
    let timeout = Duration::from_millis(100);
    client.set_write_timeout(Some(timeout)).unwrap();

    let start = Instant::now();
    let e = send(&client, b"y", &[pipe().as_fd()]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    // Some kernels end the wait a little early, as their timers are coarse.
    assert!(start.elapsed() > timeout / 2);
}

/// A send waits again if another writer takes the room before it.
#[test]
fn a_send_waits_until_other_writers_leave_it_room() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let mut other = client.try_clone().unwrap();
    let fd = pipe();
    let done = AtomicBool::new(false);

    let sent = thread::scope(|scope| {
        // The reads are much smaller than the other writes, so the socket is full most of the time.
        scope.spawn(|| while server.read(&mut [0; 512]).unwrap() > 0 {});
        let writer = scope.spawn(|| {
            while !done.load(Relaxed) {
                other.write_all(&[0; 65536]).unwrap();
            }
        });
        let sent: io::Result<Vec<_>> = (0..200)
            .map(|_| send(&client, b"y", &[fd.as_fd()]))
            .collect();
        done.store(true, Relaxed);
        writer.join().unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        sent
    });
    assert_eq!(sent.unwrap(), [1; 200]);
}

/// A send that can never succeed says so, rather than that it has to wait for room.
#[test]
fn a_send_of_too_many_buffers_doesnt_wait_for_room() {
    let (client, _server, _) = full();

    let buffers = [IoSlice::new(b"y"); 2048];
    let e = Socket::new(&client)
        .send(&Message::vectored(&buffers).with_fds(&[pipe().as_fd()]))
        .unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EMSGSIZE));
}

/// A send doesn't wait if its control data is as large as the low-water mark of the socket.
#[cfg(any(target_vendor = "apple", target_os = "netbsd"))]
#[test]
fn a_send_of_too_many_fds_for_the_low_water_mark_doesnt_wait_for_room() {
    let (client, _server) = UnixStream::pair().unwrap();
    // The mark is never higher than this.
    set_option(&client, libc::SO_SNDBUF, 512);
    fill(&client);
    let fd = pipe();
    let fds = [fd.as_fd(); 125];
    let send_fds = |num_fds| send(&client, b"y", &fds[..num_fds]).unwrap_err();

    // The control data is a header and four bytes for each file descriptor.
    let num_fds = (512 - control::space(0)) / 4;
    assert_eq!(control::space(num_fds * 4), 512);
    assert_eq!(send_fds(num_fds).raw_os_error(), Some(libc::EMSGSIZE));
    // Some platforms round the size of the control data up to a multiple of eight.
    assert_eq!(send_fds(num_fds - 2).kind(), io::ErrorKind::WouldBlock);
}

/// If a program sets the lowest low-water mark, a send with a single file descriptor doesn't wait
/// either.
#[cfg(any(target_vendor = "apple", target_os = "netbsd"))]
#[test]
fn a_send_doesnt_wait_for_room_with_the_lowest_low_water_mark() {
    let (client, _server) = UnixStream::pair().unwrap();
    set_option(&client, libc::SO_SNDLOWAT, 1);
    fill(&client);

    let e = send(&client, b"y", &[pipe().as_fd()]).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EMSGSIZE));
}

/// A send that fails leaves no file descriptors behind, even if the peer made room for the control
/// data alone.
#[cfg(any(target_vendor = "apple", target_os = "netbsd"))]
#[test]
fn a_failed_send_leaves_no_fds_behind() {
    let (client, server, len) = full();
    client.set_nonblocking(false).unwrap();
    client
        .set_write_timeout(Some(Duration::from_millis(100)))
        .unwrap();

    let control_len = control::space(4);
    thread::scope(|scope| {
        let sent = scope.spawn(|| send(&client, b"y", &[pipe().as_fd()]));
        thread::sleep(Duration::from_millis(20));
        (&server).read_exact(&mut vec![0; control_len]).unwrap();
        sent.join().unwrap().unwrap_err();
    });
    let socket = Socket::new(&server);
    let mut buffer = vec![0; len];
    let received = socket.recv(&mut buffer).unwrap();
    assert_eq!(received.bytes().len(), len - control_len);
    assert!(received.fds().is_empty());
    // File descriptors without any bytes would only come with the next read.
    server.set_nonblocking(true).unwrap();
    let error = socket.recv(&mut [0]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
}

/// A non-blocking socket that has no room left, its peer, and the number of bytes that the peer
/// has yet to read.
fn full() -> (UnixStream, UnixStream, usize) {
    let (client, server) = UnixStream::pair().unwrap();
    let len = fill(&client);

    (client, server, len)
}

/// Makes `socket` non-blocking, and sends bytes over it until it has no room left. The output is
/// the number of these bytes.
fn fill(socket: &UnixStream) -> usize {
    socket.set_nonblocking(true).unwrap();

    // Single bytes leave no room at all.
    (0..)
        .take_while(|_| match send(socket, b"x", &[]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
            sent => sent.unwrap() == 1,
        })
        .count()
}

/// Sets the option `name` of `socket`, which has to be a `c_int`, to `value`.
fn set_option(socket: &UnixStream, name: libc::c_int, value: libc::c_int) {
    // SAFETY: The option is a `c_int`.
    unsafe { Socket::new(socket).set_option(libc::SOL_SOCKET, name, &value) }.unwrap();
}
