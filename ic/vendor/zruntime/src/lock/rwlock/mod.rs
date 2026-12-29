//! A readers-writer lock for the tasks of one thread, which a future can hold across an await
//! point.
//!
//! [`RwLock`] holds a value that any number of readers can share or one writer can use. It gives
//! out an [`RwLockReadGuard`] or an [`RwLockWriteGuard`], or an [`RwLockReadGuardRc`] or an
//! [`RwLockWriteGuardRc`], which hold an `Rc` of the lock instead of borrowing it. The
//! [module documentation](super) describes what all the locks of this module promise.

pub(crate) mod state;

use std::{
    cell::{RefCell, UnsafeCell},
    fmt,
    ops::{Deref, DerefMut},
    rc::Rc,
};

use state::{Flavour, State, WaitingReader, WaitingWriter};

use crate::event::Event;

/// A readers-writer lock for the tasks of one thread, whose `read` and `write` futures wait without
/// blocking the thread.
///
/// The lock holds a value that is either shared by any number of readers or used by one writer.
/// [`read`](RwLock::read) gives an [`RwLockReadGuard`], which dereferences to the value and can be
/// held by many tasks at once. [`write`](RwLock::write) gives an [`RwLockWriteGuard`], which
/// dereferences to the value mutably and is held by one task alone.
///
/// The lock needs no runtime and works under any executor. It stays on the thread that created it:
/// it is neither [`Send`] nor [`Sync`], and nor are its guards. Threads can share a
/// [`sync::lock::RwLock`](crate::sync::lock::RwLock). A panic while a guard is held does not poison
/// the lock (see [no poisoning](super#no-poisoning)), and waiting tasks are not served in arrival
/// order (see [fairness](super#fairness)).
///
/// # Write preference
///
/// The lock prefers writers: while a writer waits for the lock, new readers wait too. A steady
/// stream of readers therefore cannot keep a writer out for good.
///
/// To keep a stream of writers from locking readers out in turn, a reader that has waited for a
/// while is let in the next time no writer holds the lock, ahead of the waiting writers (see
/// [fairness](super#fairness)). No writer takes the lock until that reader is in, even if the
/// lock is free.
///
/// A writer counts as waiting from the first poll of its [`write`](RwLock::write) future until the
/// future completes or is dropped. If the future is dropped, for example by a timeout, that writer
/// stops holding readers back.
///
/// A task that holds a read guard must not ask for another one. If a writer arrives in between, the
/// second [`read`](RwLock::read) waits for the writer, and the writer waits for the first guard,
/// which the task holds until its second `read` completes. The three wait for each other forever.
/// [`try_read`](RwLock::try_read) cannot deadlock this way, but it returns `None` in that case.
///
/// # Example
///
/// ```
/// use futures::executor::block_on;
/// use zruntime::lock::RwLock;
///
/// let lock = RwLock::new(0);
///
/// block_on(async {
///     *lock.write().await += 1;
///
///     assert_eq!(*lock.read().await, 1);
/// });
/// ```
pub struct RwLock<T>
where
    T: ?Sized,
{
    state: RefCell<State>,
    /// Where readers wait, and `writer_may_enter` where writers wait. Both are notified once the
    /// change to the state that lets the waiters in is made, and the state let go of.
    readers_may_enter: Event,
    writer_may_enter: Event,
    value: UnsafeCell<T>,
}

impl<T> RwLock<T> {
    /// Creates a lock that holds `value` and is held by nobody.
    ///
    /// This is a `const fn`, so a `thread_local!` can create a lock at compile time.
    ///
    /// # Example
    ///
    /// ```
    /// use futures::executor::block_on;
    /// use zruntime::lock::RwLock;
    ///
    /// thread_local! {
    ///     static SETTING: RwLock<&'static str> = const { RwLock::new("off") };
    /// }
    ///
    /// SETTING.with(|setting| *block_on(setting.write()) = "on");
    ///
    /// SETTING.with(|setting| assert_eq!(*block_on(setting.read()), "on"));
    /// ```
    pub const fn new(value: T) -> Self {
        Self {
            state: RefCell::new(State::new()),
            readers_may_enter: Event::new(),
            writer_may_enter: Event::new(),
            value: UnsafeCell::new(value),
        }
    }

    /// Consumes the lock and returns its value.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::RwLock;
    ///
    /// let lock = RwLock::new(String::from("kept"));
    ///
    /// assert_eq!(lock.into_inner(), "kept");
    /// ```
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

impl<T> RwLock<T>
where
    T: ?Sized,
{
    /// Acquires shared access, waiting while a writer holds or waits for the lock.
    ///
    /// Any number of readers can hold the lock at once. The returned guard gives up its share when
    /// it is dropped.
    ///
    /// A task that holds a read guard must not call this again: see
    /// [write preference](RwLock#write-preference). A reader that has waited for a while is let in
    /// ahead of the waiting writers: see [fairness](super#fairness).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes gives up the wait. The lock is not taken, and no
    /// other task is left stranded.
    ///
    /// # Example
    ///
    /// ```
    /// use futures::executor::block_on;
    /// use zruntime::lock::RwLock;
    ///
    /// let lock = RwLock::new(String::from("shared"));
    ///
    /// block_on(async {
    ///     let guard = lock.read().await;
    ///
    ///     assert_eq!(guard.len(), 6);
    /// });
    /// ```
    pub async fn read(&self) -> RwLockReadGuard<'_, T> {
        self.acquire_read(|| RwLockReadGuard(self)).await
    }

    /// Acquires exclusive access, waiting for every reader and writer to leave.
    ///
    /// While the future waits, it holds new readers back, so that a steady stream of readers cannot
    /// keep it out for good. See [write preference](RwLock#write-preference). The returned guard
    /// releases the lock when it is dropped.
    ///
    /// A free lock is taken at once, even if other writers are waiting for it, unless a waiting
    /// task is holding newcomers back. See [fairness](super#fairness).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes gives up the wait. The lock is not taken, the future
    /// stops holding readers back, and no other task is left stranded.
    ///
    /// # Example
    ///
    /// One future waits to read until another is done writing, and then sees the new value:
    ///
    /// ```
    /// use futures::{executor::block_on, future::join};
    /// use zruntime::lock::RwLock;
    ///
    /// let lock = RwLock::new(0);
    /// let mut guard = block_on(lock.write());
    ///
    /// let read = async { *lock.read().await };
    /// let write = async move {
    ///     *guard = 5;
    ///     drop(guard);
    /// };
    /// let (seen, ()) = block_on(join(read, write));
    ///
    /// assert_eq!(seen, 5);
    /// ```
    pub async fn write(&self) -> RwLockWriteGuard<'_, T> {
        self.acquire_write(|| RwLockWriteGuard(self)).await
    }

    /// Acquires shared access if no writer holds or waits for the lock, without waiting.
    ///
    /// Returns `None` if a writer holds the lock or waits for it. Other readers do not stop this
    /// call, because any number of readers can share the lock. See
    /// [write preference](RwLock#write-preference).
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::RwLock;
    ///
    /// let lock = RwLock::new(1);
    ///
    /// let first = lock.try_read().expect("nobody holds a new lock");
    /// let second = lock.try_read().expect("readers share the lock");
    /// assert_eq!(*first + *second, 2);
    ///
    /// // Readers keep writers out, for as long as they hold the lock.
    /// assert!(lock.try_write().is_none());
    /// ```
    pub fn try_read(&self) -> Option<RwLockReadGuard<'_, T>> {
        self.with_state(State::try_read)
            .then(|| RwLockReadGuard(self))
    }

    /// Acquires exclusive access if nobody holds the lock, without waiting.
    ///
    /// Returns `None` if a reader or a writer holds the lock, or if a waiting task is holding
    /// newcomers back. Other waiting writers do not count: a free lock is taken ahead of them, and
    /// one of them is woken when this guard is dropped. See [fairness](super#fairness).
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::RwLock;
    ///
    /// let lock = RwLock::new(1);
    ///
    /// let mut guard = lock.try_write().expect("nobody holds a new lock");
    /// *guard = 2;
    /// assert!(lock.try_write().is_none());
    /// assert!(lock.try_read().is_none());
    ///
    /// drop(guard);
    /// assert_eq!(*lock.try_read().expect("the writer is gone"), 2);
    /// ```
    pub fn try_write(&self) -> Option<RwLockWriteGuard<'_, T>> {
        self.with_state(State::try_write)
            .then(|| RwLockWriteGuard(self))
    }

    /// Acquires shared access like [`read`](RwLock::read), but returns a guard that holds an `Rc`
    /// of the lock instead of borrowing it.
    ///
    /// Waiting, write preference and fairness are the same as for `read`. Only the guard differs. A
    /// task that holds a read guard of either kind must not call this, or `read`, again: see
    /// [write preference](RwLock#write-preference).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes gives up the wait, as for `read`.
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
    /// use zruntime::{LocalRuntime, lock::RwLock};
    ///
    /// let lock = Rc::new(RwLock::new(String::from("shared")));
    /// let runtime = LocalRuntime::new().unwrap();
    ///
    /// runtime.block_on(async {
    ///     let guard = lock.read_rc().await;
    ///     let len = zruntime::spawn_local(async move { guard.len() });
    ///
    ///     assert_eq!(len.await.unwrap(), 6);
    /// });
    /// # }
    /// ```
    pub async fn read_rc(self: &Rc<Self>) -> RwLockReadGuardRc<T> {
        self.acquire_read(|| RwLockReadGuardRc(self.clone())).await
    }

    /// Acquires shared access if no writer holds or waits for the lock, without waiting, and
    /// returns a guard that holds an `Rc` of the lock instead of borrowing it.
    ///
    /// Returns `None` in the same cases as [`try_read`](RwLock::try_read).
    ///
    /// # Example
    ///
    /// ```
    /// use std::rc::Rc;
    ///
    /// use zruntime::lock::RwLock;
    ///
    /// let lock = Rc::new(RwLock::new(1));
    ///
    /// let first = lock.try_read_rc().expect("nobody holds a new lock");
    /// let second = lock.try_read_rc().expect("readers share the lock");
    /// assert_eq!(*first + *second, 2);
    /// assert!(lock.try_write_rc().is_none());
    /// ```
    pub fn try_read_rc(self: &Rc<Self>) -> Option<RwLockReadGuardRc<T>> {
        self.with_state(State::try_read)
            .then(|| RwLockReadGuardRc(self.clone()))
    }

    /// Acquires exclusive access like [`write`](RwLock::write), but returns a guard that holds an
    /// `Rc` of the lock instead of borrowing it.
    ///
    /// Waiting, write preference and fairness are the same as for `write`. Only the guard differs.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes gives up the wait, as for `write`.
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
    /// use zruntime::{LocalRuntime, lock::RwLock};
    ///
    /// let lock = Rc::new(RwLock::new(0));
    /// let runtime = LocalRuntime::new().unwrap();
    ///
    /// runtime.block_on(async {
    ///     let mut guard = lock.write_rc().await;
    ///     let task = zruntime::spawn_local(async move { *guard += 1 });
    ///
    ///     assert_eq!(*lock.read().await, 1);
    ///     task.await.unwrap();
    /// });
    /// # }
    /// ```
    pub async fn write_rc(self: &Rc<Self>) -> RwLockWriteGuardRc<T> {
        self.acquire_write(|| RwLockWriteGuardRc(self.clone()))
            .await
    }

    /// Acquires exclusive access if nobody holds the lock, without waiting, and returns a guard
    /// that holds an `Rc` of the lock instead of borrowing it.
    ///
    /// Returns `None` in the same cases as [`try_write`](RwLock::try_write).
    ///
    /// # Example
    ///
    /// ```
    /// use std::rc::Rc;
    ///
    /// use zruntime::lock::RwLock;
    ///
    /// let lock = Rc::new(RwLock::new(1));
    ///
    /// let guard = lock.try_write_rc().expect("nobody holds a new lock");
    /// assert!(lock.try_write_rc().is_none());
    /// assert!(lock.try_read_rc().is_none());
    ///
    /// drop(guard);
    /// assert!(lock.try_read_rc().is_some());
    /// ```
    pub fn try_write_rc(self: &Rc<Self>) -> Option<RwLockWriteGuardRc<T>> {
        self.with_state(State::try_write)
            .then(|| RwLockWriteGuardRc(self.clone()))
    }

    /// A mutable reference to the value, reached without locking.
    ///
    /// The mutable borrow of the lock guarantees that no guard exists.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::RwLock;
    ///
    /// let mut lock = RwLock::new(1);
    /// *lock.get_mut() += 1;
    ///
    /// assert_eq!(lock.into_inner(), 2);
    /// ```
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    /// Waits until this call holds a share of the lock, and returns the guard that `guard` makes
    /// of it.
    ///
    /// The waiting of [`read`](RwLock::read) and [`read_rc`](RwLock::read_rc), which differ only in
    /// the guard `guard` makes once this call holds the share. It makes the guard with no await in
    /// between, so a future that is dropped never leaves a share taken with no guard to give it up.
    async fn acquire_read<F, G>(&self, guard: F) -> G
    where
        F: FnOnce() -> G,
    {
        let mut reader = WaitingReader::new(self);
        while !reader.try_read() {
            reader.lost();
            // A reader that is starved from now on goes ahead of the writers that wait: only one
            // that holds the lock still keeps it out. So it tries again before it waits.
            if reader.try_read() {
                break;
            }
            reader.mark_waiting();
            // Nothing else runs on this thread between the try and this, so no release is missed.
            self.readers_may_enter.listen().await;
        }

        guard()
    }

    /// Waits until this call holds the lock alone, and returns the guard that `guard` makes of
    /// it.
    ///
    /// The waiting of [`write`](RwLock::write) and [`write_rc`](RwLock::write_rc), which differ
    /// only in the guard `guard` makes once this call holds the lock. It makes the guard with no
    /// await in between, so a future that is dropped never leaves the lock taken with no guard to
    /// release it.
    async fn acquire_write<F, G>(&self, guard: F) -> G
    where
        F: FnOnce() -> G,
    {
        let mut writer = WaitingWriter::register(self);
        while !writer.try_write() {
            writer.lost();
            writer.mark_waiting();
            // Nothing else runs on this thread between the try and this, so no release is missed.
            self.writer_may_enter.listen().await;
        }

        guard()
    }
}

impl<T> Flavour for RwLock<T>
where
    T: ?Sized,
{
    fn with_state<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut State) -> R,
    {
        f(&mut self.state.borrow_mut())
    }

    fn wake_readers(&self) {
        self.readers_may_enter.notify(usize::MAX);
    }

    fn wake_writer(&self) {
        self.writer_may_enter.notify(1);
    }
}

impl<T> Default for RwLock<T>
where
    T: Default,
{
    /// Creates a lock that holds `T::default()` and is held by nobody.
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for RwLock<T> {
    /// Creates a lock that holds `value` and is held by nobody.
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T> fmt::Debug for RwLock<T>
where
    T: ?Sized + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("RwLock");
        // Formats through `try_read`, so a lock that a writer merely waits for prints as
        // `<locked>`, as it does while a writer holds it.
        match self.try_read() {
            Some(guard) => s.field("value", &&*guard),
            None => s.field("value", &format_args!("<locked>")),
        };

        s.finish()
    }
}

/// Shared access to the value of an [`RwLock`], for as long as the guard lives.
///
/// Created by [`RwLock::read`] and [`RwLock::try_read`]. The guard dereferences to the value.
/// Dropping it gives up its share of the lock, and when the last reader is gone, a waiting writer
/// is woken. To keep a guard beyond the borrow of the lock, use an [`RwLockReadGuardRc`].
///
/// The guard can be held across an await. It stays on the thread of the lock: it is neither
/// [`Send`] nor [`Sync`].
#[must_use = "if unused the RwLock will immediately unlock"]
pub struct RwLockReadGuard<'a, T>(&'a RwLock<T>)
where
    T: ?Sized;

impl<T> Deref for RwLockReadGuard<'_, T>
where
    T: ?Sized,
{
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard exists, so the owner is `Reading`, which keeps every writer out, and
        // its borrow of the lock rules out `get_mut` and `into_inner`: only shared references to
        // the cell's contents can be live.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> fmt::Debug for RwLockReadGuard<'_, T>
where
    T: ?Sized + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T> Drop for RwLockReadGuard<'_, T>
where
    T: ?Sized,
{
    fn drop(&mut self) {
        self.0.read_unlock();
    }
}

/// Exclusive access to the value of an [`RwLock`], for as long as the guard lives.
///
/// Created by [`RwLock::write`] and [`RwLock::try_write`]. The guard dereferences to the value,
/// also mutably. Dropping it releases the lock and wakes the waiting readers and writer, if there
/// are any. To keep a guard beyond the borrow of the lock, use an [`RwLockWriteGuardRc`].
///
/// The guard can be held across an await. It stays on the thread of the lock: it is neither
/// [`Send`] nor [`Sync`].
#[must_use = "if unused the RwLock will immediately unlock"]
pub struct RwLockWriteGuard<'a, T>(&'a RwLock<T>)
where
    T: ?Sized;

impl<T> Deref for RwLockWriteGuard<'_, T>
where
    T: ?Sized,
{
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard exists, so the owner is `Writing`, which keeps every other guard out,
        // and its borrow of the lock rules out `get_mut` and `into_inner`: nothing else can reach
        // the cell's contents.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> DerefMut for RwLockWriteGuard<'_, T>
where
    T: ?Sized,
{
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`, this guard is the only path to the cell's contents, and `&mut
        // self` rules out a second reference taken through the guard itself.
        unsafe { &mut *self.0.value.get() }
    }
}

impl<T> fmt::Debug for RwLockWriteGuard<'_, T>
where
    T: ?Sized + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T> Drop for RwLockWriteGuard<'_, T>
where
    T: ?Sized,
{
    fn drop(&mut self) {
        self.0.write_unlock();
    }
}

/// Shared access to the value of an [`RwLock`] through an `Rc` of the lock, for as long as the
/// guard lives.
///
/// Created by [`RwLock::read_rc`] and [`RwLock::try_read_rc`]. It works like an
/// [`RwLockReadGuard`], but it borrows nothing: it can be stored in a struct or moved into a
/// spawned task. Its `Rc` keeps the lock alive.
///
/// The guard stays on the thread of the lock, like an `RwLockReadGuard`.
///
/// # Example
///
/// ```
/// use std::rc::Rc;
///
/// use futures::executor::block_on;
/// use zruntime::lock::{RwLock, RwLockReadGuardRc};
///
/// /// A view of the settings that keeps them from changing while it lives.
/// struct Snapshot {
///     settings: RwLockReadGuardRc<Vec<&'static str>>,
/// }
///
/// let settings = Rc::new(RwLock::new(vec!["verbose"]));
/// let snapshot = Snapshot {
///     settings: block_on(settings.read_rc()),
/// };
/// assert!(settings.try_write().is_none());
/// assert_eq!(*snapshot.settings, ["verbose"]);
///
/// drop(snapshot);
/// assert!(settings.try_write().is_some());
/// ```
#[must_use = "if unused the RwLock will immediately unlock"]
pub struct RwLockReadGuardRc<T>(Rc<RwLock<T>>)
where
    T: ?Sized;

impl<T> Deref for RwLockReadGuardRc<T>
where
    T: ?Sized,
{
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard exists, so the owner is `Reading`, which keeps every writer out, and
        // its clone of the `Rc` rules out `get_mut` and `into_inner`, which no shared `Rc` can
        // reach: only shared references to the cell's contents can be live.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> fmt::Debug for RwLockReadGuardRc<T>
where
    T: ?Sized + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T> Drop for RwLockReadGuardRc<T>
where
    T: ?Sized,
{
    fn drop(&mut self) {
        self.0.read_unlock();
    }
}

/// Exclusive access to the value of an [`RwLock`] through an `Rc` of the lock, for as long as the
/// guard lives.
///
/// Created by [`RwLock::write_rc`] and [`RwLock::try_write_rc`]. It works like an
/// [`RwLockWriteGuard`], but it borrows nothing: it can be stored in a struct or moved into a
/// spawned task. Its `Rc` keeps the lock alive.
///
/// The guard stays on the thread of the lock, like an `RwLockWriteGuard`.
///
/// # Example
///
/// ```
/// use std::rc::Rc;
///
/// use futures::executor::block_on;
/// use zruntime::lock::{RwLock, RwLockWriteGuardRc};
///
/// /// An edit of a document, which nobody may read until it is done.
/// struct Edit {
///     text: RwLockWriteGuardRc<String>,
/// }
///
/// let document = Rc::new(RwLock::new(String::from("draft")));
/// let mut edit = Edit {
///     text: block_on(document.write_rc()),
/// };
/// edit.text.push_str(", revised");
/// assert!(document.try_read().is_none());
///
/// drop(edit);
/// assert_eq!(*block_on(document.read()), "draft, revised");
/// ```
#[must_use = "if unused the RwLock will immediately unlock"]
pub struct RwLockWriteGuardRc<T>(Rc<RwLock<T>>)
where
    T: ?Sized;

impl<T> Deref for RwLockWriteGuardRc<T>
where
    T: ?Sized,
{
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard exists, so the owner is `Writing`, which keeps every other guard out,
        // and its clone of the `Rc` rules out `get_mut` and `into_inner`, which no shared `Rc` can
        // reach: nothing else can reach the cell's contents.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> DerefMut for RwLockWriteGuardRc<T>
where
    T: ?Sized,
{
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`, this guard is the only path to the cell's contents, and `&mut
        // self` rules out a second reference taken through the guard itself.
        unsafe { &mut *self.0.value.get() }
    }
}

impl<T> fmt::Debug for RwLockWriteGuardRc<T>
where
    T: ?Sized + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T> Drop for RwLockWriteGuardRc<T>
where
    T: ?Sized,
{
    fn drop(&mut self) {
        self.0.write_unlock();
    }
}
