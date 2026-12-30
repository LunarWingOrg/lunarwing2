//! Reads and writes of sockets, with what goes along with their bytes, end to end.

use std::{
    io::{self, IoSlice},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::{
            fs::MetadataExt,
            net::{UnixDatagram, UnixStream},
        },
    },
};

use super::is_cloexec;
use crate::{Message, Socket};

mod connect;
mod message;
mod options;
mod peer;
mod room;

/// The bytes of all the buffers of a send come out in order, with the file descriptors that went
/// along, in the order that they were sent.
#[test]
fn file_descriptors_go_along_with_the_bytes() {
    let (client, server) = stream_pair();
    let (first, second) = (pipe(), pipe());

    let bufs = [IoSlice::new(b"he"), IoSlice::new(b"llo")];
    let sent = client
        .send(&Message::vectored(&bufs).with_fds(&[first.as_fd(), second.as_fd()]))
        .unwrap();
    assert_eq!(sent, 5);
    let sent = send(&client, b", world", &[]).unwrap();
    assert_eq!(sent, 7);

    let mut buffer = [0; 5];
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"hello");
    let inodes: Vec<_> = received.fds().iter().map(inode).collect();
    assert_eq!(inodes, [inode(&first), inode(&second)]);
    assert!(!received.is_truncated());
    assert!(!received.is_control_truncated());
    let mut buffer = [0; 16];
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b", world");
    assert!(received.fds().is_empty());
}

/// A read without file descriptors takes the bytes that came along with some, and tells that some
/// came along.
#[test]
fn a_read_without_file_descriptors_takes_the_bytes_alone() {
    let (client, server) = stream_pair();
    let fd = pipe();

    send(&client, b"hello", &[fd.as_fd(); 8]).unwrap();
    send(&client, b", world", &[]).unwrap();

    // On macOS and FreeBSD, the first read can also take bytes of the second write, so it has room
    // for the five bytes sent with the file descriptors alone.
    let mut buffer = [0; 5];
    let received = server.recv_without_fds(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"hello");
    assert!(received.fds().is_empty());
    assert!(received.is_control_truncated());
    let mut buffer = [0; 16];
    let received = server.recv_without_fds(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b", world");
    assert!(!received.is_control_truncated());
}

/// The file descriptors that a read receives are close-on-exec, whatever they were in the sender.
#[test]
fn received_file_descriptors_are_close_on_exec() {
    let (client, server) = stream_pair();
    let fd = pipe();
    set_cloexec(&fd, false);

    send(&client, b"x", &[fd.as_fd()]).unwrap();
    let mut buffer = [0; 1];
    let received = server.recv(&mut buffer).unwrap();

    assert_eq!(received.fds().len(), 1);
    assert!(is_cloexec(&received.fds()[0]));
}

/// A datagram longer than the buffer of a read is truncated, and the rest of it lost, whereas the
/// bytes of a stream that don't fit wait for the next read.
#[test]
fn a_read_truncates_datagrams_alone() {
    let (client, server) = datagram_pair();
    send(&client, b"hello", &[]).unwrap();
    send(&client, b"words", &[]).unwrap();

    let mut buffer = [0; 4];
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"hell");
    assert!(received.is_truncated());
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"word");
    assert!(received.is_truncated());

    let (client, server) = stream_pair();
    send(&client, b"hello", &[]).unwrap();

    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"hell");
    assert!(!received.is_truncated());
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"o");
    assert!(!received.is_truncated());
}

/// A read fails with `WouldBlock` on a non-blocking socket that has nothing to read, and is 0
/// bytes once the peer closed its end.
#[test]
fn a_read_waits_only_as_the_socket_does() {
    let server = {
        let (_client, server) = stream_pair();
        server.get_ref().set_nonblocking(true).unwrap();

        let e = server.recv(&mut [0; 16]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);

        server
    };

    let mut buffer = [0; 16];
    let received = server.recv(&mut buffer).unwrap();
    assert!(received.bytes().is_empty());
    assert!(received.fds().is_empty());
}

/// On Linux, a read of a stream socket fails with `ECONNRESET` once the peer closed its end with
/// bytes that it was sent unread, which is the end of the input too, as all that the peer sent was
/// read before it.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_stream_peer_that_closed_with_bytes_unread_is_the_end_of_the_input() {
    let client = {
        let (client, server) = stream_pair();
        send(&client, b"unread", &[]).unwrap();
        send(&server, b"last", &[]).unwrap();

        client
    };

    let mut buffer = [0; 16];
    let received = client.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"last");
    let received = client.recv(&mut buffer).unwrap();
    assert!(received.bytes().is_empty());
    assert!(received.fds().is_empty());
}

/// A reset of a TCP connection can lose bytes that the peer sent. So a read then fails, rather than
/// tell the end of the input.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_reset_of_a_tcp_connection_is_an_error() {
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    {
        let (server, _) = listener.accept().unwrap();
        send(&client, b"unread", &[]).unwrap();
        // The peer closes its end only once the bytes came, so that it resets the connection.
        assert_eq!(server.peek(&mut [0; 1]).unwrap(), 1);
    }

    let e = Socket::new(&client).recv(&mut [0; 16]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
}

/// On Linux, a read of a socket of datagrams in sequence fails with `ECONNRESET` once the peer
/// closed its end with datagrams that it was sent unread, before the datagrams that the peer sent,
/// which the reads after it take: that is no end of the input.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_reset_comes_before_the_datagrams_of_the_peer() {
    let socket = {
        let (peer, socket) = seqpacket_pair();
        send(&peer, b"one", &[]).unwrap();
        send(&peer, b"two", &[]).unwrap();
        send(&socket, b"unread", &[]).unwrap();

        socket
    };

    let mut buffer = [0; 16];
    let e = socket.recv(&mut buffer).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
    let received = socket.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"one");
    let received = socket.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"two");
    let received = socket.recv(&mut buffer).unwrap();
    assert!(received.bytes().is_empty());
}

/// A write to a peer that closed its end fails with `EPIPE`, and raises no `SIGPIPE`, which ends a
/// process that doesn't ignore it.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_write_to_a_peer_that_closed_its_end_raises_no_sigpipe() {
    use std::{mem::MaybeUninit, ptr};

    // The thread blocks `SIGPIPE`, so that a `SIGPIPE` that the write raises stays pending on it,
    // where `sigpending` finds it: the test harness ignores the signal, but Linux ignores no signal
    // that is blocked.
    std::thread::spawn(|| {
        let sigpipe = signal_set(libc::SIGPIPE);
        // SAFETY: `sigpipe` is a set that `sigemptyset` initialized, and the old mask isn't asked
        // for.
        let ret = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &sigpipe, ptr::null_mut()) };
        assert_eq!(ret, 0);

        // The peer's end is dropped at the end of the statement.
        let (client, _) = stream_pair();
        let e = send(&client, b"x", &[]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);

        let mut pending = MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: `pending` has room for a set, which `sigpending` fills.
        assert_eq!(unsafe { libc::sigpending(pending.as_mut_ptr()) }, 0);
        // SAFETY: `sigpending` filled the set above.
        let pending = unsafe { pending.assume_init() };
        // SAFETY: `pending` is a set that `sigpending` filled.
        let raised = unsafe { libc::sigismember(&pending, libc::SIGPIPE) } == 1;
        if raised {
            // Take the signal, so that the thread doesn't end with it pending.
            let at_once = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `sigpipe` and `at_once` are initialized, and the information on the signal
            // isn't asked for.
            unsafe { libc::sigtimedwait(&sigpipe, ptr::null_mut(), &at_once) };
        }
        assert!(!raised, "the write raised `SIGPIPE`");
    })
    .join()
    .unwrap();
}

/// A send of more file descriptors than a read has room for fails, and sends nothing.
#[test]
fn a_send_takes_no_more_file_descriptors_than_a_read_has_room_for() {
    let (client, server) = stream_pair();
    server.get_ref().set_nonblocking(true).unwrap();
    let fd = pipe();

    let fds = vec![fd.as_fd(); Message::MAX_FDS + 1];
    let e = send(&client, b"x", &fds).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);

    let e = server.recv(&mut [0; 16]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
}

/// A send of file descriptors with no bytes for them to go along with fails, and sends nothing,
/// whereas one of no bytes alone sends what the socket makes of it: a stream socket nothing, and a
/// socket of datagrams a datagram of no bytes.
#[test]
fn file_descriptors_go_along_with_bytes_alone() {
    let fd = pipe();
    let (client, server) = stream_pair();
    server.get_ref().set_nonblocking(true).unwrap();

    let e = send(&client, b"", &[fd.as_fd()]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    let e = client
        .send(&Message::vectored(&[]).with_fds(&[fd.as_fd()]))
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(send(&client, b"", &[]).unwrap(), 0);
    assert_eq!(client.send(&Message::vectored(&[])).unwrap(), 0);

    let e = server.recv(&mut [0; 16]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);

    let (client, server) = datagram_pair();
    server.get_ref().set_nonblocking(true).unwrap();

    let e = send(&client, b"", &[fd.as_fd()]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(send(&client, b"", &[]).unwrap(), 0);

    let mut buffer = [0; 16];
    let received = server.recv(&mut buffer).unwrap();
    assert!(received.bytes().is_empty());
    assert!(received.fds().is_empty());
    let e = server.recv(&mut buffer).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
}

/// Bytes with no file descriptors go over a socket of any domain, such as a TCP one.
#[test]
fn bytes_alone_go_over_a_tcp_socket() {
    use std::{
        io::Read,
        net::{Ipv4Addr, TcpListener, TcpStream},
    };

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = Socket::new(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
    let (mut server, _) = listener.accept().unwrap();

    let bufs = [IoSlice::new(b"he"), IoSlice::new(b"llo")];
    assert_eq!(client.send(&Message::vectored(&bufs)).unwrap(), 5);

    let mut buffer = [0; 5];
    server.read_exact(&mut buffer).unwrap();
    assert_eq!(&buffer, b"hello");
}

/// A datagram goes to the socket at the address that it is sent to, with its file descriptors.
#[test]
fn a_datagram_goes_to_its_address() {
    let dir = TempDir::new();
    let server = Socket::new(UnixDatagram::bind(dir.0.join("socket")).unwrap());
    let client = Socket::new(UnixDatagram::unbound().unwrap());
    let fd = pipe();

    let address = server.get_ref().local_addr().unwrap();
    let sent = client
        .send_to(&Message::new(b"READY=1").with_fds(&[fd.as_fd()]), &address)
        .unwrap();
    assert_eq!(sent, 7);

    let mut buffer = [0; 16];
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"READY=1");
    let inodes: Vec<_> = received.fds().iter().map(inode).collect();
    assert_eq!(inodes, [inode(&fd)]);
}

/// On Linux, a datagram goes to the socket at the abstract address that it is sent to.
#[cfg(target_os = "linux")]
#[test]
fn a_datagram_goes_to_its_abstract_address() {
    use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};

    let name = format!("zocket-test-{}", std::process::id());
    let address = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let server = Socket::new(UnixDatagram::bind_addr(&address).unwrap());
    let client = Socket::new(UnixDatagram::unbound().unwrap());

    client.send_to(&Message::new(b"hello"), &address).unwrap();

    let mut buffer = [0; 16];
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"hello");
}

/// A datagram can't go to an unnamed address, which names no socket.
#[test]
fn a_datagram_goes_to_no_unnamed_address() {
    let client = Socket::new(UnixDatagram::unbound().unwrap());
    let address = UnixDatagram::unbound().unwrap().local_addr().unwrap();
    assert!(address.is_unnamed());

    let e = client
        .send_to(&Message::new(b"hello"), &address)
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
}

/// On Linux, the credentials of the sender go along with each message that a socket that asks for
/// them reads, whether the sender sent them or not, or the read takes file descriptors or not, and
/// with none that another socket reads.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn credentials_go_along_with_messages_to_a_socket_that_asks_for_them() {
    use crate::Credentials;

    let (client, server) = stream_pair();
    let ours = own_credentials();
    let mut buffer = [0; 16];

    send(&client, b"before", &[]).unwrap();
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(received.credentials(), None);

    server.set_pass_credentials(true).unwrap();
    send(&client, b"after", &[]).unwrap();
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(received.credentials(), Some(ours));

    let fd = pipe();
    client
        .send(
            &Message::new(b"given")
                .with_fds(&[fd.as_fd()])
                .with_credentials(ours),
        )
        .unwrap();
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(received.credentials(), Some(ours));
    assert_eq!(received.fds().len(), 1);

    let no_pid = Credentials { pid: None, ..ours };
    let e = client
        .send(&Message::new(b"x").with_credentials(no_pid))
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);

    send(&client, b"fds", &[fd.as_fd()]).unwrap();
    let received = server.recv_without_fds(&mut buffer).unwrap();
    assert_eq!(received.credentials(), Some(ours));
    assert!(received.fds().is_empty());
    assert!(received.is_control_truncated());
}

/// On Linux, a message claims no process that doesn't exist, whether it goes to the peer of its
/// socket or to an address.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_message_claims_no_process_that_doesnt_exist() {
    let dir = TempDir::new();
    let server = UnixDatagram::bind(dir.0.join("socket")).unwrap();
    let address = server.local_addr().unwrap();
    let client = Socket::new(UnixDatagram::unbound().unwrap());
    let message = Message::new(b"x").with_credentials(crate::Credentials {
        // Linux gives no process an ID above 2^22.
        pid: crate::Pid::from_raw(i32::MAX.unsigned_abs()),
        ..own_credentials()
    });
    let assert_refused = |sent: io::Result<usize>| {
        let e = sent.unwrap_err();
        // The kernel looks for the process only if this one may claim others, as root may.
        assert!(
            matches!(e.raw_os_error(), Some(libc::EPERM | libc::ESRCH)),
            "{e}"
        );
    };

    assert_refused(client.send_to(&message, &address));
    client.get_ref().connect_addr(&address).unwrap();
    assert_refused(client.send(&message));
}

/// On FreeBSD and DragonFly, the credentials of the process go along with a message as the kernel
/// attaches them. Its reader reads the bytes all the same.
#[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
#[test]
fn own_credentials_go_along_with_a_message() {
    let (client, server) = stream_pair();

    send(&client, b"\0", &[]).unwrap();
    assert!(server.borrowed().recv_credentials().is_none());

    let message = Message::new(b"\0").with_own_credentials();
    client.send(&message).unwrap();
    let credentials = server.borrowed().recv_credentials().unwrap();
    assert_eq!(credentials.cmcred_pid.unsigned_abs(), std::process::id());

    client.send(&message).unwrap();
    let mut buffer = [1; 4];
    let received = server.recv(&mut buffer).unwrap();
    assert_eq!(&*received.bytes(), b"\0");
    assert!(!received.is_control_truncated());
}

/// On FreeBSD, both file descriptors and the credentials of the process go along with a message.
#[cfg(target_os = "freebsd")]
#[test]
fn file_descriptors_go_along_with_own_credentials() {
    let (client, server) = stream_pair();
    let fd = pipe();
    let fds = [fd.as_fd()];
    let message = Message::new(b"\0").with_fds(&fds).with_own_credentials();

    client.send(&message).unwrap();
    assert!(server.borrowed().recv_credentials().is_some());

    client.send(&message).unwrap();
    let mut buffer = [1; 4];
    let received = server.recv(&mut buffer).unwrap();
    let inodes: Vec<_> = received.fds().iter().map(inode).collect();
    assert_eq!(inodes, [inode(&fd)]);
    assert!(!received.is_control_truncated());
}

/// On DragonFly, a message with both file descriptors and the credentials of the process goes
/// neither to the peer of its socket nor to an address: the kernel would drop the credentials.
#[cfg(target_os = "dragonfly")]
#[test]
fn no_file_descriptors_go_along_with_own_credentials() {
    let dir = TempDir::new();
    let server = Socket::new(UnixDatagram::bind(dir.0.join("socket")).unwrap());
    server.get_ref().set_nonblocking(true).unwrap();
    let address = server.get_ref().local_addr().unwrap();
    let client = Socket::new(UnixDatagram::unbound().unwrap());
    let fd = pipe();
    let fds = [fd.as_fd()];
    let message = Message::new(b"\0").with_fds(&fds).with_own_credentials();

    let e = client.send_to(&message, &address).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    client.get_ref().connect_addr(&address).unwrap();
    let e = client.send(&message).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);

    let e = server.recv(&mut [1; 4]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
}

/// On Linux, the credentials of this process, as they go along with its messages.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn own_credentials() -> crate::Credentials {
    // SAFETY: The calls have no preconditions.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };

    crate::Credentials {
        pid: crate::Pid::from_raw(std::process::id()),
        uid: crate::Uid::from_raw(uid),
        gid: crate::Gid::from_raw(gid),
    }
}

/// Sends `bytes` over `socket`, with `fds` along with them.
fn send(socket: impl AsFd, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
    Socket::new(socket).send(&Message::new(bytes).with_fds(fds))
}

/// A pair of connected stream sockets.
fn stream_pair() -> (Socket<UnixStream>, Socket<UnixStream>) {
    let (first, second) = UnixStream::pair().unwrap();

    (Socket::new(first), Socket::new(second))
}

/// A pair of connected sockets of datagrams.
fn datagram_pair() -> (Socket<UnixDatagram>, Socket<UnixDatagram>) {
    let (first, second) = UnixDatagram::pair().unwrap();

    (Socket::new(first), Socket::new(second))
}

/// A pair of connected sockets of datagrams in sequence (`SOCK_SEQPACKET`), which std doesn't
/// make.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn seqpacket_pair() -> (Socket<OwnedFd>, Socket<OwnedFd>) {
    use std::os::fd::FromRawFd;

    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two file descriptors that the call writes.
    let ret = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    assert_eq!(ret, 0, "{}", io::Error::last_os_error());

    // SAFETY: The call opened both file descriptors for this process, and nothing else owns them.
    let (first, second) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

    (Socket::new(first), Socket::new(second))
}

/// The set of signals that holds `signal` alone.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn signal_set(signal: libc::c_int) -> libc::sigset_t {
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `set` has room for a set, which `sigemptyset` initializes.
    assert_eq!(unsafe { libc::sigemptyset(set.as_mut_ptr()) }, 0);
    // SAFETY: `sigemptyset` initialized the set above.
    let mut set = unsafe { set.assume_init() };
    // SAFETY: `set` is a set that `sigemptyset` initialized.
    assert_eq!(unsafe { libc::sigaddset(&mut set, signal) }, 0);

    set
}

/// The read end of a new pipe.
fn pipe() -> OwnedFd {
    std::io::pipe().unwrap().0.into()
}

/// The inode of the file that `fd` is open on.
fn inode(fd: &impl AsFd) -> u64 {
    std::fs::File::from(fd.as_fd().try_clone_to_owned().unwrap())
        .metadata()
        .unwrap()
        .ino()
}

/// Makes `fd` close-on-exec, or not.
fn set_cloexec(fd: &impl AsFd, cloexec: bool) {
    let flags = if cloexec { libc::FD_CLOEXEC } else { 0 };
    // SAFETY: `fd` is open, and the call changes its flags alone.
    let ret = unsafe { libc::fcntl(fd.as_fd().as_raw_fd(), libc::F_SETFD, flags) };
    assert_eq!(ret, 0, "{}", io::Error::last_os_error());
}

/// A directory of its own for a test, which goes with it.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("zocket-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();

        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
