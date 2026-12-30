# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 0.3.0 - 2026-12-28

### ✨ Added
- Send credentials to an address too, through `Socket::send_to`.
- Send a received `Message` on, with its file descriptors.

### 💥 Breaking
- Replace the free functions with methods of `Socket`, `Message` and `Connection`. A `Socket` wraps
  a socket or a reference to one. A `Message` is what it sends and receives: bytes, and the file
  descriptors and credentials that go along with them. #23
- Make `peer_credentials`, `socket_type`, `is_listening` and `set_pass_credentials` methods of
  `Socket`. `socket_domain` is now `Socket::domain`, and `set_pass_rights` is now
  `Socket::set_pass_fds`.
- Replace `sendmsg` with `Socket::send`, and `sendmsg_to` with `Socket::send_to`. They send a
  `Message`. Create it from several buffers with `Message::vectored`, or from a single one with
  `Message::new`. Attach file descriptors with `Message::with_fds`. `MAX_FDS` is now
  `Message::MAX_FDS`.
- Replace `sendmsg_with_credentials` and `sendmsg_with_own_credentials` with a `Socket::send` of a
  `Message` that has credentials. Attach them with `Message::with_credentials` or
  `Message::with_own_credentials`.
- Replace `recvmsg` with `Socket::recv`, and `recvmsg_without_fds` with `Socket::recv_without_fds`.
  They return a `Message` in place of a `Received`. It borrows its bytes from the buffer that they
  read into.
- Replace the fields of `Received` with methods of `Message`. `into_fds()` consumes the message and
  gives you its file descriptors, as the `fds` field did. `fds()` only borrows them, while the
  message is alive. `len` is now `bytes().len()`, `credentials` is `credentials()`, `truncated` is
  `is_truncated()`, and `control_truncated` is `is_control_truncated()`.
- Replace `connect_nonblocking` with `Connection::unix`, and `connect_tcp_nonblocking` with
  `Connection::tcp`.

### 📝 Documentation
- Document how `Socket::peer_credentials` fails on DragonFly.

### 🐛 Fixed
- Fail a read of a TCP socket with `ECONNRESET` if the peer reset the connection. On Linux and
  Android, such a read reported the end of the input. The reset can lose bytes that the peer sent.
- Fail a send of both file descriptors and credentials on DragonFly. The kernel there dropped the
  credentials without an error.

## 0.2.3 - 2026-12-28

### 📦 Dependencies
- Update windows-sys to 0.101.0.

### 📝 Documentation
- Show the z-galaxy logo in the API docs.

### 🐛 Fixed
- Wait for room to send file descriptors on Apple platforms and NetBSD. A `sendmsg` to a stream
  socket with too little room for them failed there with `EMSGSIZE`. On a blocking socket, it now
  waits. On a non-blocking one, it now fails with `WouldBlock`. The docs of `sendmsg` say when it
  still fails with `EMSGSIZE`, and when a socket on Apple platforms never turns writable.

## 0.2.2 - 2026-12-26

### ✨ Added
- Read bytes without the file descriptors that come along, through `recvmsg_without_fds`.
- Let unix sockets refuse file descriptors on Linux and Android, through `set_pass_rights`.

### 📝 Documentation
- Require a green light on an issue before external pull requests.
- Say in CONTRIBUTING.md that an AI agent reviews pull requests.
- Spell out the commit message guidelines in CONTRIBUTING.md.

## 0.2.1 - 2026-12-11

### ✨ Added
- Tell the type of a socket, and on Linux its domain and if it listens.

### ♻️ Changed
- Move the checks of a socket's flags to the root of the unit tests.
- Split making a socket and connecting it out of `connect_nonblocking`.
- Move the unit tests of unix sockets into a module of their own.

### 📦 Dependencies
- Depend on windows-sys on Windows.
- Depend on libc on WASI's preview 2 too.

### 📝 Documentation
- Document that sendmsg with no FDs works on sockets of any domain.

### ⚙️ Other
- 🔌 Connect TCP sockets on Windows.
- 🔌 Connect TCP sockets on WASI's preview 2.
- 🔌 Connect TCP sockets without waiting for the connection to be made.
- 🏷️ Have `Connection` take the type of its stream as a parameter.
- 🔌 Have `connect_nonblocking` tell whether its connection is under way.
- 🔌 Make `connect_nonblocking` available on every unix platform.
- 🔌 Connect to a unix socket without waiting for its listener.

### ⚡️ Performance
- Send one buffer without file descriptors through `send(2)`.

## 0.2.0 - 2026-12-10

### 💥 Breaking
- Hold the IDs in credentials as `Uid`, `Gid` and `Pid`, not `u32`.

## 0.1.0 - 2026-12-09

### ✨ Added
- Add peer_credentials, to tell who is at the other end of a socket.
- Add recvmsg and sendmsg, to pass file descriptors and credentials.
