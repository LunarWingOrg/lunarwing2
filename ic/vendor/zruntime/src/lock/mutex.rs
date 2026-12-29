//! A mutual-exclusion lock for the tasks of one thread, which a future can hold across an await
//! point.
//!
//! [`Mutex`] holds a value that one task at a time can use. It gives out a [`MutexGuard`], or a
//! [`MutexGuardRc`] that holds an `Rc` of the mutex instead of borrowing it. The
//! [module documentation](super) describes what all the locks of this module promise.

use std::{
    cell::{Cell, UnsafeCell},
    fmt,
    ops::{Deref, DerefMut},
    rc::Rc,
};

use super::patience::WaitStart;
use crate::event::Event;

/// A mutual-exclusion lock for the tasks of one thread, whose `lock` future waits without blocking
/// the thread.
///
/// A mutex holds a value that one task at a time can use. [`lock`](Mutex::lock) and
/// [`try_lock`](Mutex::try_lock) give a [`MutexGuard`], which releases the mutex when it is
/// dropped.
///
/// The mutex needs no runtime and works under any executor. It stays on the thread that created it:
/// it is neither [`Send`] nor [`Sync`], and nor are its guards. Threads can share a
/// [`sync::lock::Mutex`](crate::sync::lock::Mutex). A panic while a guard is held does not poison
/// the mutex (see [no poisoning](super#no-poisoning)), and waiting tasks are not served in arrival
/// order (see [fairness](super#fairness)).
///
/// # Example
///
/// ```
/// use futures::executor::block_on;
/// use zruntime::lock::Mutex;
///
/// let mutex = Mutex::new(Vec::new());
///
/// block_on(async {
///     // Each guard is dropped at the end of its statement, which releases the lock again.
///     mutex.lock().await.push("first");
///     mutex.lock().await.push("second");
/// });
///
/// assert_eq!(mutex.into_inner(), ["first", "second"]);
/// ```
pub struct Mutex<T>
where
    T: ?Sized,
{
    /// Whether a guard exists.
    locked: Cell<bool>,
    /// How many waiting `lock` calls hold newcomers back, each counted from when, having waited
    /// for a while, it is woken only to find the mutex taken again, until it ends, as [`Starved`]
    /// says.
    ///
    /// While it is not zero, a newcomer, which is a `lock` that has not waited yet or a
    /// `try_lock`, does not take the mutex, even a free one.
    starved: Cell<usize>,
    /// Notified as the mutex is released, and as a starved waiter stops counting while the mutex
    /// is free.
    unlocked: Event,
    value: UnsafeCell<T>,
}

impl<T> Mutex<T> {
    /// Creates a mutex that holds `value` and is unlocked.
    ///
    /// This is a `const fn`, so a `thread_local!` can create a mutex at compile time.
    ///
    /// # Example
    ///
    /// ```
    /// use futures::executor::block_on;
    /// use zruntime::lock::Mutex;
    ///
    /// thread_local! {
    ///     static COUNT: Mutex<u32> = const { Mutex::new(0) };
    /// }
    ///
    /// COUNT.with(|count| *block_on(count.lock()) += 1);
    ///
    /// COUNT.with(|count| assert_eq!(*block_on(count.lock()), 1));
    /// ```
    pub const fn new(value: T) -> Self {
        Self {
            locked: Cell::new(false),
            starved: Cell::new(0),
            unlocked: Event::new(),
            value: UnsafeCell::new(value),
        }
    }

    /// Consumes the mutex and returns its value.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::Mutex;
    ///
    /// let mutex = Mutex::new(String::from("kept"));
    ///
    /// assert_eq!(mutex.into_inner(), "kept");
    /// ```
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

impl<T> Mutex<T>
where
    T: ?Sized,
{
    /// Acquires the lock, waiting for the current holder to release it.
    ///
    /// The returned guard releases the lock when it is dropped. A free lock is taken at once, even
    /// if other tasks are waiting for it, unless a waiting task is holding newcomers back. See
    /// [fairness](super#fairness).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes gives up the wait. The lock is not taken, and no
    /// other task is left stranded.
    ///
    /// # Example
    ///
    /// One future waits for the lock until another releases it, and then sees the new value:
    ///
    /// ```
    /// use futures::{executor::block_on, future::join};
    /// use zruntime::lock::Mutex;
    ///
    /// let mutex = Mutex::new(0);
    /// let mut guard = block_on(mutex.lock());
    ///
    /// let wait = async { *mutex.lock().await };
    /// let release = async move {
    ///     *guard = 5;
    ///     drop(guard);
    /// };
    /// let (seen, ()) = block_on(join(wait, release));
    ///
    /// assert_eq!(seen, 5);
    /// ```
    pub async fn lock(&self) -> MutexGuard<'_, T> {
        self.acquire(|| MutexGuard(self)).await
    }

    /// Acquires the lock if nobody holds it, without waiting.
    ///
    /// Returns `None` if the mutex is held, or if a waiting task is holding newcomers back. Other
    /// waiting tasks do not count: a free lock is taken ahead of them. See
    /// [fairness](super#fairness).
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::Mutex;
    ///
    /// let mutex = Mutex::new(1);
    ///
    /// let guard = mutex.try_lock().expect("nobody holds a new mutex");
    /// assert!(mutex.try_lock().is_none());
    ///
    /// drop(guard);
    /// assert!(mutex.try_lock().is_some());
    /// ```
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        self.try_acquire_as(false).then(|| MutexGuard(self))
    }

    /// Acquires the lock like [`lock`](Mutex::lock), but returns a guard that holds an `Rc` of the
    /// mutex instead of borrowing it.
    ///
    /// Waiting and fairness are the same as for `lock`. Only the guard differs.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes gives up the wait, as for `lock`.
    ///
    /// # Example
    ///
    /// The guard borrows nothing, so it can move into a spawned task:
    ///
    /// ```
    /// # #[cfg(feature = "runtime")]
    /// # {
    /// use std::rc::Rc;
    ///
    /// use zruntime::{LocalRuntime, lock::Mutex};
    ///
    /// let mutex = Rc::new(Mutex::new(0));
    /// let runtime = LocalRuntime::new().unwrap();
    ///
    /// runtime.block_on(async {
    ///     let mut guard = mutex.lock_rc().await;
    ///     let task = zruntime::spawn_local(async move { *guard += 1 });
    ///
    ///     assert_eq!(*mutex.lock().await, 1);
    ///     task.await.unwrap();
    /// });
    /// # }
    /// ```
    pub async fn lock_rc(self: &Rc<Self>) -> MutexGuardRc<T> {
        self.acquire(|| MutexGuardRc(self.clone())).await
    }

    /// Acquires the lock if nobody holds it, without waiting, and returns a guard that holds an
    /// `Rc` of the mutex instead of borrowing it.
    ///
    /// Returns `None` in the same cases as [`try_lock`](Mutex::try_lock).
    ///
    /// # Example
    ///
    /// ```
    /// use std::rc::Rc;
    ///
    /// use zruntime::lock::Mutex;
    ///
    /// let mutex = Rc::new(Mutex::new(1));
    ///
    /// let guard = mutex.try_lock_rc().expect("nobody holds a new mutex");
    /// assert!(mutex.try_lock_rc().is_none());
    ///
    /// drop(guard);
    /// assert!(mutex.try_lock_rc().is_some());
    /// ```
    pub fn try_lock_rc(self: &Rc<Self>) -> Option<MutexGuardRc<T>> {
        self.try_acquire_as(false)
            .then(|| MutexGuardRc(self.clone()))
    }

    /// A mutable reference to the value, reached without locking.
    ///
    /// The mutable borrow of the mutex guarantees that no guard exists.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::Mutex;
    ///
    /// let mut mutex = Mutex::new(1);
    /// *mutex.get_mut() += 1;
    ///
    /// assert_eq!(mutex.into_inner(), 2);
    /// ```
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    /// Waits until this call holds the lock, and returns the guard that `guard` makes of it.
    ///
    /// The waiting of [`lock`](Mutex::lock) and [`lock_rc`](Mutex::lock_rc), which differ only in
    /// the guard `guard` makes once this call holds the lock. It makes the guard with no await in
    /// between, so a future that is dropped never leaves the lock taken with no guard to release
    /// it.
    async fn acquire<F, G>(&self, guard: F) -> G
    where
        F: FnOnce() -> G,
    {
        // When this call began to wait, once it has.
        let mut since = None;
        // Counts this call among the starved waiters once it is one, until the call ends.
        let mut starved = None;
        while !self.try_acquire_as(since.is_some()) {
            if starved.is_none() && since.is_some_and(WaitStart::waited_long) {
                starved = Some(Starved::new(self));
            }
            since.get_or_insert_with(WaitStart::now);
            // Nothing else runs on this thread between the try and this, so no release is missed.
            self.unlocked.listen().await;
        }

        guard()
    }

    /// Takes the mutex if nobody holds it, and tells whether it did: as a newcomer, held back by
    /// starved waiters, until the `lock` call trying has `waited`, and whether or not they hold
    /// newcomers back from then on.
    ///
    /// A newcomer that starved waiters hold back from a free mutex waits all the same, and is not
    /// stranded: a release notifies the event, and so does a starved waiter that stops counting
    /// while the mutex is free; a notified listener that is dropped passes its notification on;
    /// and a call that has waited takes a free mutex once it is woken.
    fn try_acquire_as(&self, waited: bool) -> bool {
        if self.locked.get() || (!waited && self.starved.get() > 0) {
            return false;
        }
        self.locked.set(true);

        true
    }

    /// Releases the lock that a guard held, and wakes a task waiting for it, if there is one: what
    /// dropping a [`MutexGuard`] or a [`MutexGuardRc`] does.
    fn unlock(&self) {
        self.locked.set(false);
        // A notification whose listener is dropped before polling it is passed on to the next
        // listener, so a `lock` future abandoned after being woken strands nobody behind it.
        self.unlocked.notify(1);
    }
}

impl<T> Default for Mutex<T>
where
    T: Default,
{
    /// Creates a mutex that holds `T::default()` and is unlocked.
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for Mutex<T> {
    /// Creates a mutex that holds `value` and is unlocked.
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T> fmt::Debug for Mutex<T>
where
    T: ?Sized + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("Mutex");
        // Formats through `try_lock`, so a free mutex that a starved waiter holds newcomers back
        // from prints as `<locked>`, as it does while a guard holds it.
        match self.try_lock() {
            Some(guard) => s.field("value", &&*guard),
            None => s.field("value", &format_args!("<locked>")),
        };

        s.finish()
    }
}

/// The guard of a held [`Mutex`], through which the value is used.
///
/// Created by [`Mutex::lock`] and [`Mutex::try_lock`]. The guard dereferences to the value, also
/// mutably. Dropping it releases the mutex and wakes a waiting task, if there is one. To keep a
/// guard beyond the borrow of the mutex, use a [`MutexGuardRc`].
///
/// The guard can be held across an await. It stays on the thread of the mutex: it is neither
/// [`Send`] nor [`Sync`].
#[must_use = "if unused the Mutex will immediately unlock"]
pub struct MutexGuard<'a, T>(&'a Mutex<T>)
where
    T: ?Sized;

impl<T> Deref for MutexGuard<'_, T>
where
    T: ?Sized,
{
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard exists, so `locked` is set and only this guard clears it, and the
        // guard's borrow of the mutex rules out `get_mut` and `into_inner`: no other reference to
        // the cell's contents can be live.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T>
where
    T: ?Sized,
{
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`, this guard is the only path to the cell's contents, and `&mut
        // self` rules out a second reference taken through the guard itself.
        unsafe { &mut *self.0.value.get() }
    }
}

impl<T> fmt::Debug for MutexGuard<'_, T>
where
    T: ?Sized + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T> Drop for MutexGuard<'_, T>
where
    T: ?Sized,
{
    fn drop(&mut self) {
        self.0.unlock();
    }
}

/// The guard of a held [`Mutex`] that holds an `Rc` of the mutex instead of borrowing it.
///
/// Created by [`Mutex::lock_rc`] and [`Mutex::try_lock_rc`]. It works like a [`MutexGuard`], but it
/// borrows nothing: it can be stored in a struct or moved into a spawned task. Its `Rc` keeps the
/// mutex alive.
///
/// The guard stays on the thread of the mutex, like a `MutexGuard`.
///
/// # Example
///
/// A guard stored in a struct holds the value for as long as the struct lives:
///
/// ```
/// use std::rc::Rc;
///
/// use futures::executor::block_on;
/// use zruntime::lock::{Mutex, MutexGuardRc};
///
/// /// A log that nothing else may write to while it is open.
/// struct OpenLog {
///     lines: MutexGuardRc<Vec<String>>,
/// }
///
/// let log = Rc::new(Mutex::new(Vec::new()));
/// let mut open = OpenLog {
///     lines: block_on(log.lock_rc()),
/// };
/// open.lines.push(String::from("opened"));
/// assert!(log.try_lock().is_none());
///
/// drop(open);
/// assert_eq!(*block_on(log.lock()), ["opened"]);
/// ```
#[must_use = "if unused the Mutex will immediately unlock"]
pub struct MutexGuardRc<T>(Rc<Mutex<T>>)
where
    T: ?Sized;

impl<T> Deref for MutexGuardRc<T>
where
    T: ?Sized,
{
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard exists, so `locked` is set and only this guard clears it, and the
        // guard's clone of the `Rc` rules out `get_mut` and `into_inner`, which no shared `Rc` can
        // reach: no other reference to the cell's contents can be live.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> DerefMut for MutexGuardRc<T>
where
    T: ?Sized,
{
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`, this guard is the only path to the cell's contents, and `&mut
        // self` rules out a second reference taken through the guard itself.
        unsafe { &mut *self.0.value.get() }
    }
}

impl<T> fmt::Debug for MutexGuardRc<T>
where
    T: ?Sized + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T> Drop for MutexGuardRc<T>
where
    T: ?Sized,
{
    fn drop(&mut self) {
        self.0.unlock();
    }
}

/// Counts a `lock` call among the starved waiters of its mutex for as long as it lives, holding
/// newcomers back: from when the call, having waited for a while, finds the mutex taken after a
/// release woke it, until the call ends, with the mutex taken or given up.
///
/// A call that took the mutex stops counting while it holds it, and its release wakes whoever its
/// count held back. A call that gives up has to wake one of them itself, where it leaves the mutex
/// free: its `lock` future drops its listener before this, so a notification the listener had is
/// passed on while the count still holds newcomers back, and a newcomer that is polled in between,
/// by the waker that this wakes, finds the mutex free but not for it, and would otherwise wait for
/// good.
struct Starved<'a, T>(&'a Mutex<T>)
where
    T: ?Sized;

impl<'a, T> Starved<'a, T>
where
    T: ?Sized,
{
    fn new(mutex: &'a Mutex<T>) -> Self {
        // Cannot overflow: every starved waiter is a `lock` future, which takes more than a byte of
        // memory.
        mutex.starved.set(mutex.starved.get() + 1);

        Self(mutex)
    }
}

impl<T> Drop for Starved<'_, T>
where
    T: ?Sized,
{
    fn drop(&mut self) {
        self.0.starved.set(self.0.starved.get() - 1);
        if self.0.locked.get() {
            return;
        }

        self.0.unlocked.notify(1);
    }
}
