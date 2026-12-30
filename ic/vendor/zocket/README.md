<p align="center">
  <a href="https://github.com/z-galaxy/zocket/actions/workflows/rust.yml">
    <img alt="CI Pipeline Status" src="https://github.com/z-galaxy/zocket/actions/workflows/rust.yml/badge.svg">
  </a>
  <a href="https://docs.rs/zocket/">
    <img alt="API Documentation" src="https://docs.rs/zocket/badge.svg">
  </a>
  <a href="https://crates.io/crates/zocket">
    <img alt="crates.io" src="https://img.shields.io/crates/v/zocket">
  </a>
</p>

<h1 align="center">zocket</h1>

Pass file descriptors and credentials over unix sockets, and connect sockets without blocking.

A process can pass another the file descriptors that it has open, of files, pipes, sockets and the
like, and tell it who it is, along with the bytes that it writes to a unix socket between them: in
the control messages of `sendmsg(2)` and `recvmsg(2)`, for which std has no stable API. [`Socket`]
wraps a socket, such as one of std's, and has safe methods for these calls:

* [`Socket::send`] sends a [`Message`]: bytes, and the file descriptors and credentials that go
  along with them. [`Socket::send_to`] sends one to the socket at an address, such as that of a
  service manager.
* [`Socket::recv`] receives a [`Message`]. The message tells whether the read dropped control data,
  such as file descriptors. [`Socket::recv_without_fds`] discards the file descriptors that come
  along, for a socket that expects none.
* [`Socket::peer_credentials`] tells who is at the other end of a socket: the user, the group and
  the process.
* [`Socket::socket_type`] tells the type of a socket. On Linux and Android, [`Socket::domain`] tells
  its domain, and [`Socket::is_listening`] whether it is listening. These check a socket that
  another process passes, such as a service manager.
* On Linux and Android, [`Socket::set_pass_fds`] has a socket refuse the file descriptors that its
  peer sends it.

A [`Connection`] is a new non-blocking socket that connects without waiting for its peer:

* [`Connection::unix`] connects to a unix socket, without waiting for the listener to accept the
  connection. So a listener that has stopped accepting can't block the caller.
* [`Connection::tcp`] connects to an address over TCP, without waiting for the connection to be
  made. That takes a round trip to the peer.

A connection can still be under way when the caller gets it. One over TCP usually is. If
[`Connection::under_way`] is set, the caller waits until the connection is made before it uses the
socket.

A call waits only as long as the socket does: on a non-blocking socket, it fails with
[`WouldBlock`] if the socket isn't ready, and it is for the caller to wait until it is, with
whatever async runtime it runs on, if any.

zocket builds on unix, and on Windows and WASI's preview 2, where it has [`Connection::tcp`] alone:
elsewhere, it builds nothing.

## Example

```rust
use std::os::{fd::AsFd, unix::net::UnixStream};

use zocket::{Message, Socket};

let (client, server) = UnixStream::pair()?;
let (pipe, _) = std::io::pipe()?;

let fds = [pipe.as_fd()];
let sent = Socket::new(&client).send(&Message::new(b"hello").with_fds(&fds))?;
assert_eq!(sent, 5);

let mut buffer = [0; 16];
let message = Socket::new(&server).recv(&mut buffer)?;
assert_eq!(&*message.bytes(), b"hello");
assert_eq!(message.fds().len(), 1);
# Ok::<(), std::io::Error>(())
```

[`Socket`]: https://docs.rs/zocket/latest/zocket/struct.Socket.html
[`Socket::send`]: https://docs.rs/zocket/latest/zocket/struct.Socket.html#method.send
[`Message`]: https://docs.rs/zocket/latest/zocket/struct.Message.html
[`Socket::send_to`]: https://docs.rs/zocket/latest/zocket/struct.Socket.html#method.send_to
[`Socket::recv`]: https://docs.rs/zocket/latest/zocket/struct.Socket.html#method.recv
[`Socket::recv_without_fds`]:
    https://docs.rs/zocket/latest/zocket/struct.Socket.html#method.recv_without_fds
[`Socket::peer_credentials`]:
    https://docs.rs/zocket/latest/zocket/struct.Socket.html#method.peer_credentials
[`Socket::socket_type`]: https://docs.rs/zocket/latest/zocket/struct.Socket.html#method.socket_type
[`Socket::domain`]: https://docs.rs/zocket/latest/zocket/struct.Socket.html#method.domain
[`Socket::is_listening`]:
    https://docs.rs/zocket/latest/zocket/struct.Socket.html#method.is_listening
[`Socket::set_pass_fds`]:
    https://docs.rs/zocket/latest/zocket/struct.Socket.html#method.set_pass_fds
[`Connection`]: https://docs.rs/zocket/latest/zocket/struct.Connection.html
[`Connection::unix`]: https://docs.rs/zocket/latest/zocket/struct.Connection.html#method.unix
[`Connection::tcp`]: https://docs.rs/zocket/latest/zocket/struct.Connection.html#method.tcp
[`Connection::under_way`]:
    https://docs.rs/zocket/latest/zocket/struct.Connection.html#structfield.under_way
[`WouldBlock`]: https://doc.rust-lang.org/std/io/enum.ErrorKind.html#variant.WouldBlock
