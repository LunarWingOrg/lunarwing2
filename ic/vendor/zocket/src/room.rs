//! Wait for space to send file descriptors on Apple platforms and NetBSD.
//!
//! The kernels of these platforms compare the size of the control data with the room that a stream
//! socket has left. If the control data is larger, they fail the send with `EMSGSIZE` ("Message too
//! long") at once, even on a blocking socket. It fits once the peer has read.

use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd},
    ptr,
    time::{Duration, Instant},
};

use crate::{Socket, SocketType};

impl Socket<BorrowedFd<'_>> {
    /// Whether `error`, with which a send failed, only means that the socket has too little room
    /// left for `control_len` bytes of control data.
    ///
    /// The send had `num_buffers` buffers of bytes.
    pub(crate) fn lacks_room(
        self,
        error: &io::Error,
        control_len: usize,
        num_buffers: usize,
    ) -> io::Result<bool> {
        // Too many buffers fail with the same error. So does a datagram that is too large.
        if !is_too_long(error)
            || num_buffers > libc::IOV_MAX as usize
            || self.socket_type()? != SocketType::STREAM
        {
            return Ok(false);
        }

        // A socket takes a part of the message once it has room for as many bytes as its low-water
        // mark (`SO_SNDLOWAT`). If the control data took up all of that room, these kernels would
        // send the file descriptors without any bytes. So we don't try such a send again.
        //
        // SAFETY: The option is a `c_int`, of which any bytes are a valid value.
        let low_water_mark: libc::c_int =
            unsafe { self.option(libc::SOL_SOCKET, libc::SO_SNDLOWAT) }?;

        Ok(control_len < low_water_mark as usize)
    }

    /// Waits until the socket has room, and sends with `send`.
    ///
    /// On a non-blocking socket, this fails with an [`io::ErrorKind::WouldBlock`] error at once. On
    /// a blocking one, it tries again now and then, for the last time when the write timeout of the
    /// socket is over. If the socket still has no room, it fails with the same error. The last try
    /// can itself wait, so this can take longer than the timeout.
    pub(crate) fn wait_and_send(self, send: impl Fn() -> io::Result<usize>) -> io::Result<usize> {
        let deadline = self.send_deadline()?;
        // This tries again now and then, because `poll` doesn't tell when there is room. On Apple's
        // platforms, a socket is writable only if the receive buffer of the peer also has room for
        // as many bytes as the low-water mark of the socket (`SO_SNDLOWAT`). A small receive buffer
        // never has, but the socket takes a send all the same.
        let mut delay = MIN_DELAY;
        loop {
            let left = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => Duration::MAX,
            };
            if left.is_zero() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            sleep(delay.min(left))?;
            // If there is room for the control data, but for too few of the bytes, the kernel
            // itself waits. It starts the write timeout again each time that the peer reads.
            // Apple's platforms have no public flag for a single send that doesn't wait. NetBSD has
            // one (`MSG_NBIO`), but we treat both the same.
            match send() {
                Err(e) if is_too_long(&e) => delay = (delay * 2).min(MAX_DELAY),
                sent => return sent,
            }
        }
    }

    /// The time at which a send that starts now has to stop waiting. `None` is never.
    fn send_deadline(self) -> io::Result<Option<Instant>> {
        let now = Instant::now();
        // SAFETY: The call takes no pointer, and the socket stays open for as long as it lasts.
        let flags = unsafe { libc::fcntl(self.as_raw_fd(), libc::F_GETFL) };
        if flags == -1 {
            return Err(io::Error::last_os_error());
        }
        if flags & libc::O_NONBLOCK != 0 {
            return Ok(Some(now));
        }

        // SAFETY: The option is a `timeval`, of which any bytes are a valid value.
        let timeout: libc::timeval = unsafe { self.option(libc::SOL_SOCKET, libc::SO_SNDTIMEO) }?;
        let timeout = Duration::new(timeout.tv_sec as u64, timeout.tv_usec as u32 * 1000);
        // A socket with no timeout has one of zero.
        if timeout.is_zero() {
            return Ok(None);
        }

        Ok(now.checked_add(timeout))
    }
}

/// Sleeps for `duration`. Unlike [`std::thread::sleep`], this fails with an
/// [`io::ErrorKind::Interrupted`] error if a signal interrupts it, as a send does.
fn sleep(duration: Duration) -> io::Result<()> {
    let duration = libc::timespec {
        tv_sec: duration.as_secs() as _,
        tv_nsec: duration.subsec_nanos() as _,
    };
    // SAFETY: The call reads one `timespec`. It writes nothing, as it is given no place for that.
    match unsafe { libc::nanosleep(&duration, ptr::null_mut()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Whether `error` is the one of a message that is too long for its socket.
fn is_too_long(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EMSGSIZE)
}

/// How long a send first waits before it tries again. Each later wait is twice as long.
const MIN_DELAY: Duration = Duration::from_micros(50);

/// The longest that a send waits before it tries again.
const MAX_DELAY: Duration = Duration::from_millis(10);
