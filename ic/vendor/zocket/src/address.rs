//! The addresses of sockets, as the calls of the platform take them.

#[cfg(not(windows))]
use std::mem;
#[cfg(unix)]
use std::{
    io,
    os::unix::{ffi::OsStrExt, net::SocketAddr},
};
use std::{net, ptr};

#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock;

/// The address of a socket, as the calls of the platform take it: an `A`, such as a `sockaddr_in`.
pub(crate) struct Address<A> {
    sockaddr: A,
    /// How many bytes of `sockaddr` the calls read, at most the size of an `A`.
    len: usize,
}

impl<A> Address<A> {
    /// The start of the address.
    pub(crate) fn as_ptr(&self) -> *const A {
        ptr::from_ref(&self.sockaddr)
    }

    /// How many bytes the address takes.
    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

#[cfg(unix)]
impl TryFrom<&SocketAddr> for Address<libc::sockaddr_un> {
    type Error = io::Error;

    /// The address of a unix socket, as std builds it.
    ///
    /// # Errors
    ///
    /// An [`io::ErrorKind::InvalidInput`] error if `address` is unnamed, or names a path that
    /// leaves no room for a nul byte after it.
    fn try_from(address: &SocketAddr) -> io::Result<Self> {
        // SAFETY: All zeros is a valid `sockaddr_un`.
        let mut sockaddr: libc::sockaddr_un = unsafe { mem::zeroed() };
        sockaddr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let offset = mem::offset_of!(libc::sockaddr_un, sun_path);

        if let Some(path) = address.as_pathname() {
            let path = path.as_os_str().as_bytes();
            // The path is nul-terminated, in zeroed memory.
            if path.len() >= sockaddr.sun_path.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the path of the address leaves no room for a nul byte",
                ));
            }
            for (to, &from) in sockaddr.sun_path.iter_mut().zip(path) {
                *to = from as libc::c_char;
            }
            // QNX counts no nul byte in the length, as std doesn't there.
            let nul = usize::from(cfg!(not(target_os = "nto")));

            return Ok(Self {
                sockaddr,
                len: offset + path.len() + nul,
            });
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            #[cfg(target_os = "android")]
            use std::os::android::net::SocketAddrExt;
            #[cfg(target_os = "linux")]
            use std::os::linux::net::SocketAddrExt;

            if let Some(name) = address.as_abstract_name() {
                // The name of an abstract address follows a nul byte, and has none after it.
                if name.len() >= sockaddr.sun_path.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "the abstract name of the address is too long",
                    ));
                }
                for (to, &from) in sockaddr.sun_path[1..].iter_mut().zip(name) {
                    *to = from as libc::c_char;
                }

                return Ok(Self {
                    sockaddr,
                    len: offset + 1 + name.len(),
                });
            }
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an unnamed address names no socket",
        ))
    }
}

#[cfg(not(windows))]
impl From<&net::SocketAddrV4> for Address<libc::sockaddr_in> {
    /// The address of an IPv4 socket, as std builds it.
    fn from(address: &net::SocketAddrV4) -> Self {
        // SAFETY: All zeros is a valid `sockaddr_in`.
        let mut sockaddr: libc::sockaddr_in = unsafe { mem::zeroed() };
        sockaddr.sin_family = libc::AF_INET as libc::sa_family_t;
        sockaddr.sin_port = address.port().to_be();
        // The octets are in the order of the network, as the address is held, so they are taken as
        // they are.
        sockaddr.sin_addr.s_addr = u32::from_ne_bytes(address.ip().octets());

        Self {
            sockaddr,
            len: size_of::<libc::sockaddr_in>(),
        }
    }
}

#[cfg(not(windows))]
impl From<&net::SocketAddrV6> for Address<libc::sockaddr_in6> {
    /// The address of an IPv6 socket, as std builds it.
    fn from(address: &net::SocketAddrV6) -> Self {
        // SAFETY: All zeros is a valid `sockaddr_in6`.
        let mut sockaddr: libc::sockaddr_in6 = unsafe { mem::zeroed() };
        sockaddr.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        sockaddr.sin6_port = address.port().to_be();
        sockaddr.sin6_flowinfo = address.flowinfo();
        sockaddr.sin6_addr.s6_addr = address.ip().octets();
        sockaddr.sin6_scope_id = address.scope_id();

        Self {
            sockaddr,
            len: size_of::<libc::sockaddr_in6>(),
        }
    }
}

#[cfg(windows)]
impl From<&net::SocketAddrV4> for Address<WinSock::SOCKADDR_IN> {
    /// The address of an IPv4 socket, as std builds it.
    fn from(address: &net::SocketAddrV4) -> Self {
        let sockaddr = WinSock::SOCKADDR_IN {
            sin_family: WinSock::AF_INET,
            sin_port: address.port().to_be(),
            sin_addr: WinSock::IN_ADDR {
                // The octets are in the order of the network, as the address is held, so they are
                // taken as they are.
                S_un: WinSock::IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes(address.ip().octets()),
                },
            },
            sin_zero: [0; 8],
        };

        Self {
            sockaddr,
            len: size_of::<WinSock::SOCKADDR_IN>(),
        }
    }
}

#[cfg(windows)]
impl From<&net::SocketAddrV6> for Address<WinSock::SOCKADDR_IN6> {
    /// The address of an IPv6 socket, as std builds it.
    fn from(address: &net::SocketAddrV6) -> Self {
        let sockaddr = WinSock::SOCKADDR_IN6 {
            sin6_family: WinSock::AF_INET6,
            sin6_port: address.port().to_be(),
            sin6_flowinfo: address.flowinfo(),
            sin6_addr: WinSock::IN6_ADDR {
                u: WinSock::IN6_ADDR_0 {
                    Byte: address.ip().octets(),
                },
            },
            Anonymous: WinSock::SOCKADDR_IN6_0 {
                sin6_scope_id: address.scope_id(),
            },
        };

        Self {
            sockaddr,
            len: size_of::<WinSock::SOCKADDR_IN6>(),
        }
    }
}
