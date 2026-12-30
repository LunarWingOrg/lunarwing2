//! What the options of a socket tell of it.

use std::{
    net::{Ipv4Addr, TcpListener},
    os::{
        fd::AsFd,
        unix::net::{UnixDatagram, UnixStream},
    },
};

use crate::{Socket, SocketType};

/// A socket is of the type that it was made with, whatever its domain.
#[test]
fn a_socket_is_of_the_type_that_it_was_made_with() {
    let (stream, _) = UnixStream::pair().unwrap();
    assert_eq!(type_of(&stream), SocketType::STREAM);
    let (datagrams, _) = UnixDatagram::pair().unwrap();
    assert_eq!(type_of(&datagrams), SocketType::DGRAM);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let (seqpacket, _) = super::seqpacket_pair();
        assert_eq!(seqpacket.socket_type().unwrap(), SocketType::SEQPACKET);
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    assert_eq!(type_of(&listener), SocketType::STREAM);
}

/// A file descriptor of anything but a socket has no options of a socket.
#[test]
fn a_pipe_has_no_options_of_a_socket() {
    let error = Socket::new(super::pipe()).socket_type().unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOTSOCK));
}

/// A type prints as the C library names it, or as its number if it has no constant here.
#[test]
fn a_type_prints_as_the_c_library_names_it() {
    assert_eq!(format!("{:?}", SocketType::STREAM), "SOCK_STREAM");
    assert_eq!(format!("{:?}", SocketType::DGRAM), "SOCK_DGRAM");
    assert_eq!(format!("{:?}", SocketType::SEQPACKET), "SOCK_SEQPACKET");
    assert_eq!(format!("{:?}", SocketType::from_raw(4242)), "4242");
    assert_eq!(SocketType::from_raw(libc::SOCK_STREAM), SocketType::STREAM);
    assert_eq!(SocketType::STREAM.as_raw(), libc::SOCK_STREAM);
}

/// A socket is of the domain that it was made with.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_socket_is_of_the_domain_that_it_was_made_with() {
    use crate::Domain;

    let (stream, _) = UnixStream::pair().unwrap();
    assert_eq!(Socket::new(&stream).domain().unwrap(), Domain::UNIX);
    let (datagrams, _) = UnixDatagram::pair().unwrap();
    assert_eq!(Socket::new(&datagrams).domain().unwrap(), Domain::UNIX);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    assert_eq!(Socket::new(&listener).domain().unwrap(), Domain::INET);

    let error = Socket::new(super::pipe()).domain().unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOTSOCK));
}

/// A domain prints as the C library names it, or as its number if it has no constant here.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_domain_prints_as_the_c_library_names_it() {
    use crate::Domain;

    assert_eq!(format!("{:?}", Domain::UNIX), "AF_UNIX");
    assert_eq!(format!("{:?}", Domain::INET), "AF_INET");
    assert_eq!(format!("{:?}", Domain::INET6), "AF_INET6");
    assert_eq!(format!("{:?}", Domain::from_raw(libc::AF_NETLINK)), "16");
    assert_eq!(Domain::from_raw(libc::AF_UNIX), Domain::UNIX);
    assert_eq!(Domain::UNIX.as_raw(), libc::AF_UNIX);
}

/// A socket listens once `listen(2)` has it do, and one that connects never does.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_socket_listens_once_it_is_told_to() {
    use std::{net::TcpStream, os::unix::net::UnixListener};

    let dir = super::TempDir::new();
    let path = dir.0.join("socket");
    let listener = UnixListener::bind(&path).unwrap();
    assert!(Socket::new(&listener).is_listening().unwrap());
    let client = UnixStream::connect(&path).unwrap();
    assert!(!Socket::new(&client).is_listening().unwrap());
    let (server, _) = listener.accept().unwrap();
    assert!(!Socket::new(&server).is_listening().unwrap());
    let (stream, _) = UnixStream::pair().unwrap();
    assert!(!Socket::new(&stream).is_listening().unwrap());

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    assert!(Socket::new(&listener).is_listening().unwrap());
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    assert!(!Socket::new(&client).is_listening().unwrap());

    let error = Socket::new(super::pipe()).is_listening().unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOTSOCK));
}

/// A unix socket that takes no file descriptors fails their sends, where the kernel has the option,
/// and goes on taking bytes alone, and file descriptors again once it is told to.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_socket_that_takes_no_file_descriptors_fails_their_sends() {
    let (client, server) = super::stream_pair();
    if !refuse_file_descriptors(&server) {
        return;
    }
    let fd = super::pipe();

    let error = super::send(&client, b"x", &[fd.as_fd()]).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    super::send(&client, b"y", &[]).unwrap();
    let mut buffer = [0; 2];
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"y");

    server.set_pass_fds(true).unwrap();
    super::send(&client, b"z", &[fd.as_fd()]).unwrap();
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"z");
    assert_eq!(received.fds().len(), 1);

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let error = Socket::new(&listener).set_pass_fds(false).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}

/// A connection takes file descriptors as its listener did when the connection was made.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_connection_takes_file_descriptors_as_its_listener_did() {
    use std::os::unix::net::UnixListener;

    let dir = super::TempDir::new();
    let path = dir.0.join("socket");
    let listener = UnixListener::bind(&path).unwrap();
    let early = UnixStream::connect(&path).unwrap();
    if !refuse_file_descriptors(&listener) {
        return;
    }
    let late = UnixStream::connect(&path).unwrap();
    let _accepted = [listener.accept().unwrap(), listener.accept().unwrap()];
    let fd = super::pipe();

    super::send(&early, b"x", &[fd.as_fd()]).unwrap();
    let error = super::send(&late, b"x", &[fd.as_fd()]).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
}

/// The type of `socket`.
fn type_of(socket: impl AsFd) -> SocketType {
    Socket::new(socket).socket_type().unwrap()
}

/// Has `socket` take no file descriptors, and tells whether it does, which it does but where the
/// kernel has no such option, before Linux 6.16.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn refuse_file_descriptors(socket: &impl AsFd) -> bool {
    match Socket::new(socket).set_pass_fds(false) {
        Ok(()) => true,
        Err(e) => {
            assert_eq!(e.raw_os_error(), Some(libc::ENOPROTOOPT), "{e}");

            false
        }
    }
}
