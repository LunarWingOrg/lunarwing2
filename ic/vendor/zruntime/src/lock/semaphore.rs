//! A semaphore for the tasks of one thread: a lock that up to a set number of tasks can hold at
//! once.
//!
//! [`Semaphore`] keeps a count of permits. It gives out each permit through a [`SemaphoreGuard`],
//! or through a [`SemaphoreGuardRc`] that holds an `Rc` of the semaphore instead of borrowing it.
//! The [module documentation](super) describes what all the locks of this module promise.

use std::{cell::Cell, fmt, mem, rc::Rc};

use super::patience::WaitStart;
use crate::event::Event;

/// An async semaphore for the tasks of one thread: a count of permits that tasks take and give
/// back.
///
/// A semaphore limits how many tasks do something at once, such as hold a connection or have a
/// request in flight. [`acquire`](Semaphore::acquire) and [`try_acquire`](Semaphore::try_acquire)
/// take a permit and give it out as a [`SemaphoreGuard`], which returns the permit when it is
/// dropped. `acquire` waits, without blocking the thread, while no permit is free.
/// [`add_permits`](Semaphore::add_permits) adds permits, and [`SemaphoreGuard::forget`] removes one
/// for good.
///
/// The semaphore needs no runtime and works under any executor. It stays on the thread that created
/// it: it is neither [`Send`] nor [`Sync`], and nor are its guards. Threads can share a
/// [`sync::lock::Semaphore`](crate::sync::lock::Semaphore). Waiting tasks are not served in arrival
/// order: see [fairness](super#fairness).
///
/// # Example
///
/// A semaphore that lets two tasks in at a time:
///
/// ```
/// use futures::executor::block_on;
/// use zruntime::lock::Semaphore;
///
/// let semaphore = Semaphore::new(2);
///
/// block_on(async {
///     let first = semaphore.acquire().await;
///     let _second = semaphore.acquire().await;
///     // Both permits are out, so a third task waits until one comes back.
///     assert!(semaphore.try_acquire().is_none());
///
///     drop(first);
///     let _third = semaphore.acquire().await;
/// });
/// ```
pub struct Semaphore {
    /// How many permits are free.
    ///
    /// At most [`Semaphore::MAX_PERMITS`] where `new` or `add_permits` sets it, which keeps it
    /// from ever wrapping. A guard gives its permit back as it is dropped, which can report no
    /// error, so the count must have room for every permit that can come back, and the other half
    /// of what a `usize` counts is more than there can be: each guard takes at least four bytes of
    /// memory, on every target the standard library supports, so fewer than a quarter of what a
    /// `usize` counts can exist at once.
    permits: Cell<usize>,
    /// How many waiting `acquire` calls hold newcomers back, each counted from when, having waited
    /// for a while, it is woken only to find no permit free, until it ends, as [`Starved`] says.
    ///
    /// While it is not zero, a newcomer, which is an `acquire` that has not waited yet or a
    /// `try_acquire`, takes no permit, even a free one.
    starved: Cell<usize>,
    /// Notified as permits are given back or added, and as a starved waiter stops counting while
    /// permits are free.
    ///
    /// The notifications add to the listeners notified already rather than count them. A counting
    /// notification reaches no new listener while one it reached has not run yet, so two permits
    /// given back in a row would wake one waiter and leave the next waiting beside a free permit.
    /// An additional one wakes one more listener for each permit, and a listener dropped with one
    /// passes it on as additional, so a waiter that gives up strands nobody.
    released: Event,
}

impl Semaphore {
    /// The largest number of free permits that [`new`](Semaphore::new) and
    /// [`add_permits`](Semaphore::add_permits) allow. It is `usize::MAX / 2`.
    ///
    /// The other half of the range is kept for permits that come back, because a guard cannot
    /// report an error when it returns its permit. The number of free permits can still go past
    /// this value when permits that were out come back. After that, `add_permits` panics even for
    /// one permit.
    pub const MAX_PERMITS: usize = usize::MAX >> 1;

    /// Creates a semaphore with `permits` free permits.
    ///
    /// This is a `const fn`, so a `thread_local!` can create a semaphore at compile time.
    ///
    /// # Panics
    ///
    /// Panics if `permits` is more than [`MAX_PERMITS`](Semaphore::MAX_PERMITS).
    ///
    /// # Example
    ///
    /// ```
    /// use futures::executor::block_on;
    /// use zruntime::lock::Semaphore;
    ///
    /// thread_local! {
    ///     static DOWNLOADS: Semaphore = const { Semaphore::new(4) };
    /// }
    ///
    /// DOWNLOADS.with(|downloads| {
    ///     let _download = block_on(downloads.acquire());
    /// });
    /// ```
    pub const fn new(permits: usize) -> Self {
        assert!(
            permits <= Self::MAX_PERMITS,
            "more permits than a semaphore can have free"
        );

        Self {
            permits: Cell::new(permits),
            starved: Cell::new(0),
            released: Event::new(),
        }
    }

    /// Takes a permit, waiting while none is free.
    ///
    /// The returned guard gives the permit back when it is dropped. A free permit is taken at once,
    /// even if other tasks are waiting for one, unless a waiting task is holding newcomers back.
    /// See [fairness](super#fairness).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes gives up the wait. No permit is taken, and no other
    /// task is left stranded.
    ///
    /// # Example
    ///
    /// One future waits for the only permit until another gives it back:
    ///
    /// ```
    /// use futures::{executor::block_on, future::join};
    /// use zruntime::lock::Semaphore;
    ///
    /// let semaphore = Semaphore::new(1);
    /// let permit = block_on(semaphore.acquire());
    ///
    /// let wait = async {
    ///     let _permit = semaphore.acquire().await;
    /// };
    /// let give_back = async move { drop(permit) };
    ///
    /// block_on(join(wait, give_back));
    /// ```
    pub async fn acquire(&self) -> SemaphoreGuard<'_> {
        self.take(|| SemaphoreGuard(self)).await
    }

    /// Takes a permit if one is free, without waiting.
    ///
    /// Returns `None` if no permit is free, or if a waiting task is holding newcomers back. Other
    /// waiting tasks do not count: a free permit is taken ahead of them. See
    /// [fairness](super#fairness).
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::Semaphore;
    ///
    /// let semaphore = Semaphore::new(1);
    ///
    /// let permit = semaphore.try_acquire().expect("a new semaphore has its permit free");
    /// assert!(semaphore.try_acquire().is_none());
    ///
    /// drop(permit);
    /// assert!(semaphore.try_acquire().is_some());
    /// ```
    #[inline]
    pub fn try_acquire(&self) -> Option<SemaphoreGuard<'_>> {
        self.try_take_as(false).then(|| SemaphoreGuard(self))
    }

    /// Takes a permit like [`acquire`](Semaphore::acquire), but returns a guard that holds an `Rc`
    /// of the semaphore instead of borrowing it.
    ///
    /// Waiting and fairness are the same as for `acquire`. Only the guard differs.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes gives up the wait, as for `acquire`.
    ///
    /// # Example
    ///
    /// The guard borrows nothing, so it can move into a spawned task, which returns the permit when
    /// it is done:
    ///
    /// ```
    /// # #[cfg(feature = "runtime")]
    /// # {
    /// use std::{rc::Rc, time::Duration};
    ///
    /// use zruntime::{LocalRuntime, lock::Semaphore};
    ///
    /// let runtime = LocalRuntime::new().unwrap();
    /// // At most two of the tasks are at work at once.
    /// let semaphore = Rc::new(Semaphore::new(2));
    ///
    /// runtime.block_on(async {
    ///     let mut tasks = Vec::new();
    ///     for _ in 0..4 {
    ///         let permit = semaphore.acquire_rc().await;
    ///         let work = runtime.sleep(Duration::from_millis(1));
    ///         tasks.push(zruntime::spawn_local(async move {
    ///             work.await;
    ///             drop(permit);
    ///         }));
    ///     }
    ///
    ///     for task in tasks {
    ///         task.await.unwrap();
    ///     }
    /// });
    /// # }
    /// ```
    pub async fn acquire_rc(self: &Rc<Self>) -> SemaphoreGuardRc {
        self.take(|| SemaphoreGuardRc(Some(self.clone()))).await
    }

    /// Takes a permit if one is free, without waiting, and returns a guard that holds an `Rc` of
    /// the semaphore instead of borrowing it.
    ///
    /// Returns `None` in the same cases as [`try_acquire`](Semaphore::try_acquire).
    ///
    /// # Example
    ///
    /// ```
    /// use std::rc::Rc;
    ///
    /// use zruntime::lock::Semaphore;
    ///
    /// let semaphore = Rc::new(Semaphore::new(1));
    ///
    /// let permit = semaphore
    ///     .try_acquire_rc()
    ///     .expect("a new semaphore has its permit free");
    /// assert!(semaphore.try_acquire_rc().is_none());
    ///
    /// drop(permit);
    /// assert!(semaphore.try_acquire_rc().is_some());
    /// ```
    #[inline]
    pub fn try_acquire_rc(self: &Rc<Self>) -> Option<SemaphoreGuardRc> {
        self.try_take_as(false)
            .then(|| SemaphoreGuardRc(Some(self.clone())))
    }

    /// Adds `n` free permits and wakes up to `n` waiting tasks.
    ///
    /// Adding zero permits does nothing.
    ///
    /// # Panics
    ///
    /// Panics if the addition would leave more than [`MAX_PERMITS`](Semaphore::MAX_PERMITS) permits
    /// free.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::Semaphore;
    ///
    /// let semaphore = Semaphore::new(0);
    /// assert!(semaphore.try_acquire().is_none());
    ///
    /// semaphore.add_permits(2);
    /// let _first = semaphore.try_acquire().expect("two permits were added");
    /// let _second = semaphore.try_acquire().expect("two permits were added");
    /// assert!(semaphore.try_acquire().is_none());
    /// ```
    pub fn add_permits(&self, n: usize) {
        if n == 0 {
            return;
        }
        let added = self
            .permits
            .get()
            .checked_add(n)
            .filter(|&added| added <= Self::MAX_PERMITS)
            .expect("more permits than a semaphore can have free");
        self.permits.set(added);

        self.released.notify_additional(n);
    }

    /// Waits until this call holds a permit, and hands it out in the guard that `guard` makes.
    ///
    /// The waiting of [`acquire`](Semaphore::acquire) and [`acquire_rc`](Semaphore::acquire_rc),
    /// which differ only in the guard they have `guard` make. The guard is made as soon as the
    /// permit is taken, with no await in between, so a future that is dropped never leaves a permit
    /// taken with no guard to give it back.
    async fn take<F, G>(&self, guard: F) -> G
    where
        F: FnOnce() -> G,
    {
        // When this call began to wait, once it has.
        let mut since = None;
        // Counts this call among the starved waiters once it is one, until the call ends.
        let mut starved = None;
        while !self.try_take_as(since.is_some()) {
            if starved.is_none() && since.is_some_and(WaitStart::waited_long) {
                starved = Some(Starved::new(self));
            }
            since.get_or_insert_with(WaitStart::now);
            // Nothing else runs on this thread between the try and this, so no release is missed.
            self.released.listen().await;
        }

        // Made before `starved` is dropped, as that can wake a waker that panics, and `starved` is
        // dropped by hand, not as this returns: the guard, a local then, gives the permit back as
        // the panic unwinds, where a value being returned is leaked.
        let guard = guard();
        drop(starved);

        guard
    }

    /// Takes a permit if one is free, and tells whether it did: as a newcomer, held back by
    /// starved waiters, until the `acquire` call trying has `waited`, and whether or not they hold
    /// newcomers back from then on.
    ///
    /// A newcomer that starved waiters hold back from a free permit waits all the same, and is not
    /// stranded: a starved waiter that stops counting while permits are free wakes as many tasks
    /// as there are free permits, as [`Starved`] says; every permit given back or added wakes one
    /// more; a notified listener that is dropped passes its notification on; and a call that has
    /// waited takes a free permit once it is woken.
    #[inline]
    fn try_take_as(&self, waited: bool) -> bool {
        if !waited && self.starved.get() > 0 {
            return false;
        }
        let Some(left) = self.permits.get().checked_sub(1) else {
            return false;
        };
        self.permits.set(left);

        true
    }

    /// Gives back the permit a guard held, and wakes one more task waiting for a permit, if there
    /// is one: what dropping a [`SemaphoreGuard`] or a [`SemaphoreGuardRc`] does.
    fn release(&self) {
        // Cannot overflow, as `permits` says.
        self.permits.set(self.permits.get() + 1);
        self.released.notify_additional(1);
    }
}

impl fmt::Debug for Semaphore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Semaphore")
            .field("permits", &self.permits.get())
            .finish()
    }
}

/// A permit taken from a [`Semaphore`]. The guard returns the permit when it is dropped.
///
/// Created by [`Semaphore::acquire`] and [`Semaphore::try_acquire`]. Dropping the guard gives the
/// permit back and wakes a waiting task, if there is one. [`forget`](SemaphoreGuard::forget) keeps
/// the permit out for good instead. To keep a guard beyond the borrow of the semaphore, use a
/// [`SemaphoreGuardRc`].
///
/// The guard can be held across an await. It stays on the thread of the semaphore: it is neither
/// [`Send`] nor [`Sync`].
#[must_use = "if unused the Semaphore will immediately give the permit back"]
pub struct SemaphoreGuard<'a>(&'a Semaphore);

impl SemaphoreGuard<'_> {
    /// Consumes the guard without returning its permit.
    ///
    /// The semaphore has one permit fewer for good.
    ///
    /// # Example
    ///
    /// ```
    /// use zruntime::lock::Semaphore;
    ///
    /// let semaphore = Semaphore::new(2);
    ///
    /// semaphore
    ///     .try_acquire()
    ///     .expect("a new semaphore has its permits free")
    ///     .forget();
    ///
    /// let _last = semaphore.try_acquire().expect("one permit is left");
    /// assert!(semaphore.try_acquire().is_none());
    /// ```
    pub fn forget(self) {
        // The guard holds nothing to drop but the permit its drop would give back.
        mem::forget(self);
    }
}

impl fmt::Debug for SemaphoreGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SemaphoreGuard").field(self.0).finish()
    }
}

impl Drop for SemaphoreGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// A permit taken from a [`Semaphore`], held through an `Rc` of the semaphore instead of a borrow.
/// The guard returns the permit when it is dropped.
///
/// Created by [`Semaphore::acquire_rc`] and [`Semaphore::try_acquire_rc`]. It works like a
/// [`SemaphoreGuard`], but it borrows nothing: it can be stored in a struct or moved into a spawned
/// task. Its `Rc` keeps the semaphore alive. [`forget`](SemaphoreGuardRc::forget) keeps the permit
/// out for good.
///
/// The guard stays on the thread of the semaphore, like a `SemaphoreGuard`.
///
/// # Example
///
/// A connection holds a permit for as long as it is open:
///
/// ```
/// use std::rc::Rc;
///
/// use futures::executor::block_on;
/// use zruntime::lock::{Semaphore, SemaphoreGuardRc};
///
/// /// An open connection, one of as many as the semaphore has permits.
/// struct Connection {
///     _permit: SemaphoreGuardRc,
/// }
///
/// let slots = Rc::new(Semaphore::new(1));
/// let connection = Connection {
///     _permit: block_on(slots.acquire_rc()),
/// };
/// assert!(slots.try_acquire().is_none());
///
/// drop(connection);
/// assert!(slots.try_acquire().is_some());
/// ```
#[must_use = "if unused the Semaphore will immediately give the permit back"]
pub struct SemaphoreGuardRc(
    /// The semaphore, until `forget` takes it out so that the drop finds nothing to give back.
    Option<Rc<Semaphore>>,
);

impl SemaphoreGuardRc {
    /// Consumes the guard without returning its permit.
    ///
    /// The semaphore has one permit fewer for good. The guard still drops its `Rc` of the
    /// semaphore.
    ///
    /// # Example
    ///
    /// ```
    /// use std::rc::Rc;
    ///
    /// use zruntime::lock::Semaphore;
    ///
    /// let semaphore = Rc::new(Semaphore::new(1));
    ///
    /// semaphore
    ///     .try_acquire_rc()
    ///     .expect("a new semaphore has its permit free")
    ///     .forget();
    ///
    /// assert!(semaphore.try_acquire().is_none());
    /// assert_eq!(Rc::strong_count(&semaphore), 1);
    /// ```
    pub fn forget(mut self) {
        // Lets go of the `Rc` here, so that the drop that follows finds no permit to give back.
        self.0 = None;
    }
}

impl fmt::Debug for SemaphoreGuardRc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_tuple("SemaphoreGuardRc");
        // Only `forget` takes the `Rc` out, and nothing can print the guard after it.
        if let Some(semaphore) = &self.0 {
            s.field(&**semaphore);
        }

        s.finish()
    }
}

impl Drop for SemaphoreGuardRc {
    fn drop(&mut self) {
        let Some(semaphore) = &self.0 else {
            return;
        };

        semaphore.release();
    }
}

/// Counts an `acquire` call among the starved waiters of its semaphore for as long as it lives,
/// holding newcomers back: from when the call, having waited for a while, is woken only to find no
/// permit free, until the call ends, with a permit taken or given up.
///
/// Either way, it wakes as many tasks as there are permits free once it has stopped counting. The
/// newcomers it held back while permits were free wait for those permits, and nothing else may
/// wake them: the releases that freed the permits notified the listeners there were then, and the
/// call's own listener, which its `acquire` future drops before this, passes on a notification it
/// had while the count still holds newcomers back. Waking one task would not do: it would take one
/// permit and wake nobody, and leave the others waiting beside the permits still free. A task
/// woken to find every permit taken again just waits again.
struct Starved<'a>(&'a Semaphore);

impl<'a> Starved<'a> {
    fn new(semaphore: &'a Semaphore) -> Self {
        // Cannot overflow: every starved waiter is an `acquire` future, which takes more than a
        // byte of memory.
        semaphore.starved.set(semaphore.starved.get() + 1);

        Self(semaphore)
    }
}

impl Drop for Starved<'_> {
    fn drop(&mut self) {
        self.0.starved.set(self.0.starved.get() - 1);

        self.0.released.notify_additional(self.0.permits.get());
    }
}
