#![cfg_attr(unix, doc = include_str!("../README.md"))]
// The README's examples pass file descriptors over the sockets of `std::os::unix::net`, which only
// unix platforms have.
#![cfg_attr(not(unix), doc = include_str!("not-unix.md"))]
#![doc(html_root_url = "https://docs.rs/zocket/0.3.0")]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/z-galaxy/.github/8d9eb5d5bd67d316138c9ffb00bc905054d09de1/data/logo.svg"
)]
// The crate builds nothing on platforms that can't make a socket, such as WASI's preview 1.
#![cfg(any(unix, windows, all(target_os = "wasi", not(target_env = "p1"))))]
#![deny(missing_docs, rust_2018_idioms)]

mod address;
mod connect;
pub use connect::Connection;
#[cfg(unix)]
mod control;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod credentials;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use credentials::Credentials;
#[cfg(unix)]
mod ids;
#[cfg(unix)]
pub use ids::{Gid, Pid, Uid};
#[cfg(unix)]
mod message;
#[cfg(unix)]
pub use message::Message;
#[cfg(unix)]
mod options;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use options::Domain;
#[cfg(unix)]
pub use options::SocketType;
#[cfg(unix)]
mod peer;
#[cfg(unix)]
pub use peer::PeerCredentials;
#[cfg(unix)]
mod recv;
#[cfg(any(target_vendor = "apple", target_os = "netbsd"))]
mod room;
#[cfg(unix)]
mod send;
#[cfg(unix)]
mod socket;
#[cfg(unix)]
pub use socket::Socket;

#[cfg(test)]
mod tests;
