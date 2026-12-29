//! Async locks and other primitives for the tasks of one thread, which suspend the task instead of
//! blocking the thread.
//!
//! * [`Mutex`] and [`RwLock`] are locks whose guards can be held across an await.
//! * [`Semaphore`] is a lock that up to a set number of tasks can hold at once. It counts permits
//!   instead of holding a value. Use it to cap how many tasks do something at once, such as hold a
//!   connection.
//! * [`Barrier`] makes a number of tasks wait for each other.
//! * [`OnceCell`] holds a value that is set once, by an initialiser that may await. Tasks can wait
//!   for the value.
//!
//! A [`RefCell`] does not suit tasks that keep a value while they wait for something else. If a
//! task holds a borrow of it across an await, another task that borrows the same cell meanwhile
//! panics, unless both only read the value. The types here suspend that task until it is its turn.
//! A value that is used for a few instructions, with no await in between, can stay in a `RefCell`.
//!
//! # One thread or several
//!
//! The locks and the other primitives here, their guards and the futures that wait for them stay on
//! the thread that created them: they are neither [`Send`] nor [`Sync`]. So they need no atomic
//! operation of their own, and the value in a lock can be of any type, such as an [`Rc`]. Use the
//! locks of [`sync::lock`](crate::sync::lock) to share a value between threads. They have the same
//! API, except that their guards come from calls such as
//! [`Mutex::lock_arc`](crate::sync::lock::Mutex::lock_arc) where the ones here come from calls such
//! as [`Mutex::lock_rc`].
//!
//! The types are built on [`Event`](crate::Event) and need no runtime. They work under any executor
//! that runs their tasks on the thread they are on, and outside of a task as well.
//!
//! # Borrowed or shared guards
//!
//! Each lock has two kinds of guard. [`Mutex::lock`], [`RwLock::read`] and [`RwLock::write`] give a
//! guard that borrows the lock. [`Mutex::lock_rc`], [`RwLock::read_rc`] and [`RwLock::write_rc`]
//! are called on an `Rc` of the lock. They give a guard that holds a clone of the `Rc` and borrows
//! nothing, so it can be stored in a struct or moved into a spawned task. Both kinds wait and treat
//! other waiting tasks in the same way. A [`Semaphore`] has the same two kinds, through
//! [`Semaphore::acquire`] and [`Semaphore::acquire_rc`].
//!
//! # Example
//!
//! Two tasks of a [`LocalRuntime`] each add one to a count that they read, and write back only
//! after a while. The lock keeps the other task from reading the count in between:
//!
//! ```
//! # #[cfg(feature = "runtime")]
//! # {
//! use std::{rc::Rc, time::Duration};
//!
//! use zruntime::{LocalRuntime, lock::Mutex};
//!
//! let runtime = LocalRuntime::new().unwrap();
//! let count = Rc::new(Mutex::new(0));
//!
//! runtime.block_on(async {
//!     let tasks = [1, 2].map(|_| {
//!         let count = count.clone();
//!         let work = runtime.sleep(Duration::from_millis(1));
//!
//!         zruntime::spawn_local(async move {
//!             let mut guard = count.lock().await;
//!             let seen = *guard;
//!             work.await;
//!             *guard = seen + 1;
//!         })
//!     });
//!     for task in tasks {
//!         task.await.unwrap();
//!     }
//!
//!     assert_eq!(*count.lock().await, 2);
//! });
//! # }
//! ```
//!
//! # No poisoning
//!
//! A panic while a guard is held does not poison the lock. The guard is dropped when the panic
//! unwinds, or when the future that holds it is dropped, and this releases the lock. The next task
//! to take it sees the value as the panicking code left it, possibly half-way through an update.
//!
//! * A [`Semaphore`] has no value, so a guard dropped during a panic just gives its permit back.
//! * A [`Barrier`] has no guard. A task that panics instead of arriving leaves the others waiting,
//!   as with [`std::sync::Barrier`].
//! * A [`OnceCell`] is not poisoned either. If an initialiser panics, the cell stays empty and the
//!   next task that asks for the value runs its own initialiser.
//!
//! # Fairness
//!
//! The locks are not strictly fair: tasks do not always get a lock in the order they asked for it.
//!
//! [`Mutex::lock`], [`RwLock::read`], [`RwLock::write`] and [`Semaphore::acquire`] first try to
//! take the lock. If the try succeeds, the task gets the lock ahead of the tasks that are already
//! waiting. A `lock`, `write` or `acquire` succeeds when the lock or a permit is free, and a `read`
//! succeeds when no writer holds the lock or waits for it. This keeps a contended lock busy: the
//! running task can take the lock as it is released, instead of the lock staying free until a
//! waiting task has been woken and has run. The `_rc` calls, such as [`Mutex::lock_rc`], work in
//! the same way.
//!
//! A waiting task that is woken and finds the lock taken again goes back to waiting, behind the
//! tasks that started waiting after it did.
//!
//! Newcomers are calls that have not waited yet. They can keep a task waiting only for a limited
//! time. A task that has waited for a while, and is then woken only to find the lock taken again,
//! holds newcomers back until it gets the lock or gives up:
//!
//! * A [`Mutex`] or [`Semaphore`] that such a task waits for is not given to a newcomer, even while
//!   the mutex is free or the semaphore has free permits. A newcomer `lock` or `acquire` waits
//!   behind the task. [`try_lock`](Mutex::try_lock) and [`try_acquire`](Semaphore::try_acquire)
//!   return `None`. A task that was already waiting can still take the lock ahead of the task that
//!   holds newcomers back, which then waits again, behind every task that has started waiting
//!   since.
//! * An [`RwLock`] that such a writer waits for is not given to a newcomer `write`, in the same
//!   way, or to [`try_write`](RwLock::try_write).
//! * A reader that has waited for a while, and is then woken only to find a writer holding the
//!   [`RwLock`] or waiting for it, is let in the next time no writer holds the lock. It goes ahead
//!   of the waiting writers, and no writer takes the lock until the reader is in. Other readers are
//!   still held back by a waiting writer: see [write preference](#write-preference).
//!
//! On targets where the standard library has no clock, such as `wasm32-unknown-unknown`, a task
//! cannot tell how long it has waited. There, a task holds newcomers back the first time it is
//! woken and finds the lock taken.
//!
//! The tasks that initialise a [`OnceCell`] take turns in the order that a [`Mutex`] serves its
//! waiters.
//!
//! # Write preference
//!
//! An [`RwLock`] prefers writers: while a writer waits for the lock, new readers wait too. A task
//! that holds a read guard must therefore not ask for another one, because that can wait forever.
//! See [write preference](RwLock#write-preference).
//!
//! # Giving up a wait
//!
//! Dropping a future before it completes gives up the wait, which is safe: a timeout or a `select`
//! can do it. The lock is not taken, and no other waiting task is left stranded. This holds for
//! [`Mutex::lock`], [`RwLock::read`], [`RwLock::write`], their `_rc` variants,
//! [`Semaphore::acquire`] and [`Semaphore::acquire_rc`]. A dropped `acquire` future takes no
//! permit.
//!
//! Dropping the future of [`Barrier::wait`] after its first poll and before it completes withdraws
//! the task's arrival, unless the round has already completed. The barrier then needs that arrival
//! again, so nobody is released early. If the round completed before the drop, the dropped task is
//! not counted towards the next round.
//!
//! Dropping the future of [`OnceCell::get_or_init`], [`OnceCell::get_or_try_init`] or
//! [`OnceCell::set`] gives up the call. If the call was running the initialiser, the initialiser's
//! future is dropped with it, the cell stays empty, and the next task waiting to initialise the
//! cell runs its own initialiser. Dropping the future of [`OnceCell::wait`] gives up the wait and
//! affects no other task.
//!
//! [`RefCell`]: std::cell::RefCell
//! [`Rc`]: std::rc::Rc
//! [`LocalRuntime`]: https://docs.rs/zruntime/latest/zruntime/type.LocalRuntime.html

pub(crate) mod barrier;
mod mutex;
mod once_cell;
pub(crate) mod patience;
pub(crate) mod rwlock;
mod semaphore;

pub use barrier::{Barrier, BarrierWaitResult};
pub use mutex::{Mutex, MutexGuard, MutexGuardRc};
pub use once_cell::OnceCell;
pub use rwlock::{
    RwLock, RwLockReadGuard, RwLockReadGuardRc, RwLockWriteGuard, RwLockWriteGuardRc,
};
pub use semaphore::{Semaphore, SemaphoreGuard, SemaphoreGuardRc};
