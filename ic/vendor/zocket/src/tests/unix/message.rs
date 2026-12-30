//! What a message holds, whether it is one to send or a received one.

use std::{
    io::{IoSlice, Read},
    os::{fd::AsFd, unix::net::UnixStream},
};

use super::{inode, pipe, send, stream_pair};
use crate::{Message, Socket};

/// The bytes of several buffers come out as one, in order.
#[test]
fn the_bytes_of_several_buffers_come_out_as_one() {
    let buffers = [IoSlice::new(b"he"), IoSlice::new(b""), IoSlice::new(b"llo")];
    assert_eq!(&*Message::vectored(&buffers).bytes(), b"hello");
    assert!(Message::vectored(&[]).bytes().is_empty());
}

/// A message to send borrows its file descriptors, so there are none to take out of it.
#[test]
fn a_message_to_send_has_no_file_descriptors_to_take_out() {
    let fd = pipe();
    let fds = [fd.as_fd()];
    let message = Message::new(b"x").with_fds(&fds);

    assert_eq!(message.fds().len(), 1);
    assert!(message.into_fds().is_empty());
}

/// The file descriptors that are taken out of a received message stay open without it.
#[test]
fn file_descriptors_that_are_taken_out_outlive_their_message() {
    let (client, server) = stream_pair();
    let (first, second) = (pipe(), pipe());
    send(&client, b"x", &[first.as_fd(), second.as_fd()]).unwrap();

    let fds = server.recv(&mut [0; 1]).unwrap().into_fds();
    let inodes: Vec<_> = fds.iter().map(inode).collect();
    assert_eq!(inodes, [inode(&first), inode(&second)]);
}

/// A received message closes its file descriptors when it is dropped.
#[test]
fn a_received_message_closes_its_file_descriptors() {
    let (client, server) = stream_pair();
    let mut peer = pass_socket(&client);

    {
        let mut buffer = [0; 1];
        let received = server.recv(&mut buffer).unwrap();
        assert_eq!(received.fds().len(), 1);
    }

    assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
}

/// A received message closes its file descriptors when others replace them.
#[test]
fn a_received_message_closes_file_descriptors_that_are_replaced() {
    let (client, server) = stream_pair();
    let mut peer = pass_socket(&client);

    let fd = pipe();
    let fds = [fd.as_fd()];
    let mut buffer = [0; 1];
    let message = server.recv(&mut buffer).unwrap().with_fds(&fds);
    let inodes: Vec<_> = message.fds().iter().map(inode).collect();
    assert_eq!(inodes, [inode(&fd)]);

    assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
}

/// A received message can be sent on as it is, with its file descriptors.
#[test]
fn a_received_message_can_be_sent_on() {
    let (client, server) = stream_pair();
    let (next_client, next_server) = stream_pair();
    let fd = pipe();
    send(&client, b"hello", &[fd.as_fd()]).unwrap();

    let mut buffer = [0; 16];
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(next_client.send(&received).unwrap(), 5);

    let mut buffer = [0; 16];
    let received = next_server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"hello");
    let inodes: Vec<_> = received.fds().iter().map(inode).collect();
    assert_eq!(inodes, [inode(&fd)]);
}

/// Passes one end of a new pair of sockets over `socket`. The output is the other end.
///
/// A read of it fails with `WouldBlock` until the passed end is closed.
fn pass_socket(socket: &Socket<UnixStream>) -> UnixStream {
    let (peer, passed) = UnixStream::pair().unwrap();
    peer.set_nonblocking(true).unwrap();
    send(socket, b"x", &[passed.as_fd()]).unwrap();

    peer
}
