//! An event, channels and locks that threads can share.
//!
//! * [`Event`] is a notification that tasks can wait for.
//! * [`mpmc`] is a multi-producer, multi-consumer channel, bounded or unbounded, that gives each
//!   message to one receiver. It requires the `mpmc` feature.
//! * [`broadcast`] is a multi-producer, multi-consumer channel that gives each message to every
//!   receiver. It requires the `broadcast` feature.
//! * [`lock`] has an async mutex, readers-writer lock, semaphore and barrier, and a cell that is
//!   set once. It requires the `lock` feature.
//!
//! They need no runtime and work under any executor and from any thread, inside a task or outside
//! one.
//!
//! Each of them has a counterpart at the root of the crate, such as
//! [`zruntime::Event`](crate::Event), for the tasks of one thread. If all the tasks that use one
//! stay on one thread, use that counterpart: it has the same API, needs no lock and no atomic
//! operation of its own, and costs less. The only names that differ are those of the guards that
//! hold a pointer to their lock, and of the calls that give them, as that is an `Rc` there and not
//! an `Arc`: `Mutex::lock_arc` and `MutexGuardArc` are `Mutex::lock_rc` and `MutexGuardRc`.
//!
//! [`mpmc`]: https://docs.rs/zruntime/latest/zruntime/sync/mpmc/index.html
//! [`broadcast`]: https://docs.rs/zruntime/latest/zruntime/sync/broadcast/index.html
//! [`lock`]: https://docs.rs/zruntime/latest/zruntime/sync/lock/index.html

#[cfg(feature = "broadcast")]
pub mod broadcast;
mod event;
#[cfg(feature = "lock")]
pub mod lock;
#[cfg(feature = "mpmc")]
pub mod mpmc;

pub use event::{Event, EventListener};
