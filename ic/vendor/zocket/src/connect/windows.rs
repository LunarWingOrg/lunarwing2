//! Connecting a TCP socket through Winsock.

use std::{
    io,
    net::{Ipv4Addr, TcpStream, UdpSocket},
    os::windows::io::{AsRawSocket, FromRawSocket, OwnedSocket, RawSocket},
    ptr,
    sync::Once,
};

use windows_sys::Win32::Networking::WinSock;

use super::Connection;
use crate::address::Address;

/// A stream socket that is yet to be connected.
pub(super) struct StreamSocket(OwnedSocket);

impl StreamSocket {
    /// A new non-blocking stream socket of `family`. No child process inherits it.
    pub(super) fn new(family: WinSock::ADDRESS_FAMILY) -> io::Result<Self> {
        start_winsock();
        // SAFETY: The call needs Winsock started, which `start_winsock` saw to.
        let socket = unsafe {
            WinSock::WSASocketW(
                i32::from(family),
                WinSock::SOCK_STREAM,
                0,
                ptr::null(),
                0,
                WinSock::WSA_FLAG_OVERLAPPED | WinSock::WSA_FLAG_NO_HANDLE_INHERIT,
            )
        };
        if socket == WinSock::INVALID_SOCKET {
            return Err(last_error());
        }
        // SAFETY: The call opened `socket` for this process, and nothing else owns it.
        let socket = unsafe { OwnedSocket::from_raw_socket(socket as RawSocket) };
        let mut nonblocking: u32 = 1;
        // SAFETY: `FIONBIO` reads a `u32` from where the call points, which `nonblocking` is, and
        // `socket` stays open for as long as the call lasts.
        let ret = unsafe {
            WinSock::ioctlsocket(
                socket.as_raw_socket() as WinSock::SOCKET,
                WinSock::FIONBIO,
                &mut nonblocking,
            )
        };
        if ret != 0 {
            return Err(last_error());
        }

        Ok(Self(socket))
    }

    /// Starts to connect the socket to `address`, an address of its family.
    pub(super) fn connect<A>(self, address: &Address<A>) -> io::Result<Connection<TcpStream>> {
        // SAFETY: `address` holds as many bytes as the call reads, and the socket stays open for as
        // long as the call lasts.
        let ret = unsafe {
            WinSock::connect(
                self.0.as_raw_socket() as WinSock::SOCKET,
                address.as_ptr().cast(),
                address.len() as i32,
            )
        };
        let under_way = ret != 0;
        if under_way {
            let error = last_error();
            // A call that failed with `WSAEWOULDBLOCK` left the connection under way, for the
            // caller to wait out on the socket.
            if error.raw_os_error() != Some(WinSock::WSAEWOULDBLOCK) {
                return Err(error);
            }
        }

        Ok(Connection {
            stream: TcpStream::from(self.0),
            under_way,
        })
    }
}

/// Has std start Winsock, once, before the first socket of this crate is made.
///
/// Only std may start it: it does so once, as it makes its first socket, for calls to start it
/// that race each other are unsafe on Wine. A socket of std's own, made and dropped, has it started
/// for the sockets of this crate as well.
fn start_winsock() {
    static START: Once = Once::new();

    START.call_once(|| {
        // std starts Winsock before it makes the socket, so it is started even if the bind fails.
        let _ = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
    });
}

/// The error of the last call to Winsock that failed on this thread.
fn last_error() -> io::Error {
    // SAFETY: The call has no preconditions.
    io::Error::from_raw_os_error(unsafe { WinSock::WSAGetLastError() })
}
