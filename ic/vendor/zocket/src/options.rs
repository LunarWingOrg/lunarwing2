//! Socket options: what the type and the domain of a socket can be, and the methods of [`Socket`]
//! that read and set an option.

use std::{
    fmt, io,
    mem::MaybeUninit,
    os::fd::{AsFd, AsRawFd},
};

use crate::Socket;

/// The type of a socket, such as [`SocketType::STREAM`]: how the bytes go over it.
///
/// Its [`Debug`](fmt::Debug) output is the name that the C library gives it, such as
/// `SOCK_STREAM`, or its number for a type that has no constant here.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SocketType(i32);

impl SocketType {
    /// A stream of bytes, over a connection (`SOCK_STREAM`).
    pub const STREAM: Self = Self(libc::SOCK_STREAM);
    /// Datagrams, each on its own (`SOCK_DGRAM`).
    pub const DGRAM: Self = Self(libc::SOCK_DGRAM);
    /// Datagrams in order, over a connection (`SOCK_SEQPACKET`).
    pub const SEQPACKET: Self = Self(libc::SOCK_SEQPACKET);

    /// The socket type `raw`, as the C library numbers it.
    pub const fn from_raw(raw: i32) -> Self {
        Self(raw)
    }

    /// The type, as the C library numbers it.
    pub const fn as_raw(self) -> i32 {
        self.0
    }
}

impl fmt::Debug for SocketType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match *self {
            Self::STREAM => "SOCK_STREAM",
            Self::DGRAM => "SOCK_DGRAM",
            Self::SEQPACKET => "SOCK_SEQPACKET",
            Self(raw) => return write!(f, "{raw}"),
        };

        f.write_str(name)
    }
}

/// The domain of a socket, such as [`Domain::UNIX`]: the family of its addresses.
///
/// Its [`Debug`](fmt::Debug) output is the name that the C library gives it, such as `AF_UNIX`, or
/// its number for a domain that has no constant here.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Domain(i32);

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Domain {
    /// Unix sockets, addressed by a path or an abstract name (`AF_UNIX`).
    pub const UNIX: Self = Self(libc::AF_UNIX);
    /// IPv4 (`AF_INET`).
    pub const INET: Self = Self(libc::AF_INET);
    /// IPv6 (`AF_INET6`).
    pub const INET6: Self = Self(libc::AF_INET6);

    /// The domain `raw`, as the C library numbers it.
    pub const fn from_raw(raw: i32) -> Self {
        Self(raw)
    }

    /// The domain, as the C library numbers it.
    pub const fn as_raw(self) -> i32 {
        self.0
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl fmt::Debug for Domain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match *self {
            Self::UNIX => "AF_UNIX",
            Self::INET => "AF_INET",
            Self::INET6 => "AF_INET6",
            Self(raw) => return write!(f, "{raw}"),
        };

        f.write_str(name)
    }
}

/// The option that has a unix socket take the file descriptors that its peer sends it, which Linux
/// has from 6.16 on, and which libc has for SPARC alone: 83 in `include/uapi/asm-generic/socket.h`
/// of the kernel's sources, as on MIPS and PowerPC, which number some other options apart, and 92
/// on SPARC (`arch/sparc/include/uapi/asm/socket.h`).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const SO_PASSRIGHTS: libc::c_int =
    if cfg!(any(target_arch = "sparc", target_arch = "sparc64")) {
        92
    } else {
        83
    };

impl<S> Socket<S>
where
    S: AsFd,
{
    /// The value of the option `name` at `level`.
    ///
    /// # Safety
    ///
    /// `T` has to be the type of the option, or one that holds more of it than the kernel writes,
    /// of which any bytes, zeroes included, are a valid value.
    pub(crate) unsafe fn option<T>(&self, level: libc::c_int, name: libc::c_int) -> io::Result<T> {
        let mut value = MaybeUninit::<T>::zeroed();
        let mut len = size_of::<T>() as libc::socklen_t;
        // SAFETY: `value` has room for the `len` bytes that the call writes at most, and the socket
        // stays open for as long as the call lasts.
        let ret = unsafe {
            libc::getsockopt(
                self.as_raw_fd(),
                level,
                name,
                value.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `value` was zeroed, the kernel wrote a `T` over it, or part of one, and the
        // caller makes sure that any bytes make a valid `T`.
        Ok(unsafe { value.assume_init() })
    }

    /// Sets the option `name` at `level` to `value`.
    ///
    /// # Safety
    ///
    /// `T` has to be the type of the option.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        test
    ))]
    pub(crate) unsafe fn set_option<T>(
        &self,
        level: libc::c_int,
        name: libc::c_int,
        value: &T,
    ) -> io::Result<()> {
        // SAFETY: `value` holds the `T` that the call reads, and the socket stays open for as long
        // as the call lasts.
        let ret = unsafe {
            libc::setsockopt(
                self.as_raw_fd(),
                level,
                name,
                std::ptr::from_ref(value).cast(),
                size_of::<T>() as libc::socklen_t,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(())
    }
}
