//! Who holds a readers-writer lock and who waits for it, and what its calls make of that, whether
//! the tasks that share the lock are on one thread or on several.
//!
//! A lock keeps its [`State`] beside two events: one that the `read` calls that wait listen to, and
//! one that the `write` calls do. The two flavours of the lock differ in how they get at the state
//! and in the events, which is what [`Flavour`] has of them, and in nothing else that is here.

use std::{mem, num::NonZeroUsize};

use crate::lock::patience::WaitStart;

/// What each flavour of a readers-writer lock does in a way of its own, and the releases, which
/// both do alike with it.
pub(crate) trait Flavour {
    /// Runs `f` on the state of the lock, which nothing else gets at meanwhile.
    fn with_state<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut State) -> R;

    /// Wakes every `read` that waits.
    fn wake_readers(&self);

    /// Wakes a `write` that waits, unless one that was woken before has not run yet.
    ///
    /// A `write` that is dropped after it was woken passes the wake-up on to the next, so one that
    /// is given up strands nobody behind it.
    fn wake_writer(&self);

    /// Gives up the share of the lock that a read guard held, and wakes a writer waiting for it
    /// once the last reader is gone: what dropping a read guard does.
    fn read_unlock(&self) {
        if self.with_state(State::remove_reader) {
            self.wake_writer();
        }
    }

    /// Releases the lock that a write guard held, and wakes the readers and the writer waiting for
    /// it: what dropping a write guard does.
    fn write_unlock(&self) {
        self.with_state(|state| state.owner = Owner::Unlocked);
        // Who gets in next is settled by the waiters' tries on the state they find once they wake,
        // so waking both sides can let nobody in early.
        self.wake_readers();
        self.wake_writer();
    }
}

/// What every `read` and `write` decides on.
///
/// A lock holds it for the few instructions that check and update it, never across an await, nor as
/// it wakes a task.
pub(crate) struct State {
    owner: Owner,
    /// The `write` calls that wait, from their first poll until they have the lock or give up.
    writers_waiting: usize,
    /// The waiting writers that hold newcomer writers back.
    writers_starved: usize,
    /// The waiting readers that are let in ahead of waiting writers, and hold every writer back.
    readers_starved: usize,
}

impl State {
    /// The state of a lock that nobody holds or waits for.
    pub(crate) const fn new() -> Self {
        Self {
            owner: Owner::Unlocked,
            writers_waiting: 0,
            writers_starved: 0,
            readers_starved: 0,
        }
    }

    /// Takes a share of the lock if no writer holds or waits for it, and tells whether it did: the
    /// try of a call that does not wait.
    pub(crate) fn try_read(&mut self) -> bool {
        self.writers_waiting == 0 && self.admit_reader()
    }

    /// Takes the lock if nobody holds it and no starved task holds newcomers back, and tells
    /// whether it did: the try of a call that does not wait.
    pub(crate) fn try_write(&mut self) -> bool {
        self.writers_starved == 0 && self.admit_writer()
    }

    /// Counts one more reader in, unless a writer holds the lock.
    fn admit_reader(&mut self) -> bool {
        self.owner = match self.owner {
            Owner::Writing => return false,
            Owner::Unlocked => Owner::Reading(NonZeroUsize::MIN),
            Owner::Reading(readers) => Owner::Reading(
                readers
                    .checked_add(1)
                    .expect("more readers than a usize counts"),
            ),
        };

        true
    }

    /// Lets a writer in, unless someone holds the lock or a starved reader waits for it.
    fn admit_writer(&mut self) -> bool {
        if !matches!(self.owner, Owner::Unlocked) || self.readers_starved > 0 {
            return false;
        }
        self.owner = Owner::Writing;

        true
    }

    /// Counts a reader out, and tells whether it was the last.
    fn remove_reader(&mut self) -> bool {
        let Owner::Reading(readers) = self.owner else {
            unreachable!("a read guard exists only while the owner is reading");
        };
        let left = NonZeroUsize::new(readers.get() - 1);
        self.owner = left.map_or(Owner::Unlocked, Owner::Reading);

        left.is_none()
    }
}

/// A `read` call that waits for a lock.
///
/// Once it has waited for a while, and is woken only to find a writer holding the lock or waiting
/// for it, it is starved: it then enters whenever no writer holds the lock, and holds every writer
/// back until it has entered or given up.
pub(crate) struct WaitingReader<'a, L>
where
    L: Flavour + ?Sized,
{
    rwlock: &'a L,
    /// When the call began to wait, if it has.
    since: Option<WaitStart>,
    /// Whether this reader counts in [`State::readers_starved`].
    starved: bool,
}

impl<'a, L> WaitingReader<'a, L>
where
    L: Flavour + ?Sized,
{
    pub(crate) fn new(rwlock: &'a L) -> Self {
        Self {
            rwlock,
            since: None,
            starved: false,
        }
    }

    /// Enters if no writer holds the lock, and, unless this reader is starved, none waits for it,
    /// and tells whether it did.
    pub(crate) fn try_read(&mut self) -> bool {
        self.rwlock.with_state(|state| {
            if (!self.starved && state.writers_waiting > 0) || !state.admit_reader() {
                return false;
            }
            if mem::take(&mut self.starved) {
                state.readers_starved -= 1;
            }

            true
        })
    }

    /// Records that this call could not enter, after a notification woke it if it has waited.
    ///
    /// A reader that has waited for long by then is starved from then on.
    pub(crate) fn lost(&mut self) {
        let Some(since) = self.since else {
            return;
        };
        if self.starved || !since.waited_long() {
            return;
        }
        self.starved = true;
        self.rwlock.with_state(|state| state.readers_starved += 1);
    }

    /// Records that this call is about to wait.
    pub(crate) fn mark_waiting(&mut self) {
        self.since.get_or_insert_with(WaitStart::now);
    }
}

impl<L> Drop for WaitingReader<'_, L>
where
    L: Flavour + ?Sized,
{
    fn drop(&mut self) {
        if !self.starved {
            return;
        }
        let wake_writer = self.rwlock.with_state(|state| {
            state.readers_starved -= 1;

            state.readers_starved == 0 && matches!(state.owner, Owner::Unlocked)
        });

        // A writer woken while starved readers held it back has gone back to waiting, for the last
        // of them to let go of the lock. None of them took it, so none will: wake a writer here.
        if wake_writer {
            self.rwlock.wake_writer();
        }
    }
}

/// Counts a `write` call as waiting for as long as its future lives, so that readers are held
/// back only while a writer really is waiting: a `write` dropped before it is granted stops
/// counting, and lets the readers it was holding back in again unless another writer holds or waits
/// for the lock.
///
/// Once it has waited for a while, and is woken only to find the lock taken, or held back by
/// starved readers, it is starved too: it then holds newcomer writers back until it has the lock or
/// gives up.
pub(crate) struct WaitingWriter<'a, L>
where
    L: Flavour + ?Sized,
{
    rwlock: &'a L,
    /// Whether this writer counts in [`State::writers_waiting`].
    counted: bool,
    /// When the call began to wait, if it has.
    since: Option<WaitStart>,
    /// Whether this writer counts in [`State::writers_starved`].
    starved: bool,
}

impl<'a, L> WaitingWriter<'a, L>
where
    L: Flavour + ?Sized,
{
    /// Counts the call in.
    pub(crate) fn register(rwlock: &'a L) -> Self {
        rwlock.with_state(|state| state.writers_waiting += 1);

        Self {
            rwlock,
            counted: true,
            since: None,
            starved: false,
        }
    }

    /// Takes the lock if nobody holds it, no starved reader waits for it and, until this call has
    /// waited, no starved writer holds newcomers back, and tells whether it did.
    pub(crate) fn try_write(&mut self) -> bool {
        self.rwlock.with_state(|state| {
            if (self.since.is_none() && state.writers_starved > 0) || !state.admit_writer() {
                return false;
            }
            self.counted = false;
            state.writers_waiting -= 1;
            if mem::take(&mut self.starved) {
                state.writers_starved -= 1;
            }

            true
        })
    }

    /// Records that this call could not take the lock, after a notification woke it if it has
    /// waited.
    ///
    /// A writer that has waited for long by then is starved from then on.
    pub(crate) fn lost(&mut self) {
        let Some(since) = self.since else {
            return;
        };
        if self.starved || !since.waited_long() {
            return;
        }
        self.starved = true;
        self.rwlock.with_state(|state| state.writers_starved += 1);
    }

    /// Records that this call is about to wait.
    pub(crate) fn mark_waiting(&mut self) {
        self.since.get_or_insert_with(WaitStart::now);
    }
}

impl<L> Drop for WaitingWriter<'_, L>
where
    L: Flavour + ?Sized,
{
    fn drop(&mut self) {
        if !self.counted {
            return;
        }
        let (wake_readers, wake_writer) = self.rwlock.with_state(|state| {
            state.writers_waiting -= 1;
            if self.starved {
                state.writers_starved -= 1;
            }

            (
                state.writers_waiting == 0 && !matches!(state.owner, Owner::Writing),
                // The future drops its listener before this, so a notification the listener had is
                // passed on while this writer still holds newcomer writers back: one that listened
                // in between, finding the lock free but not for it, waits for this wake, with
                // nobody else to wake it.
                self.starved && matches!(state.owner, Owner::Unlocked),
            )
        });

        if wake_readers {
            self.rwlock.wake_readers();
        }
        if wake_writer {
            self.rwlock.wake_writer();
        }
    }
}

/// Who currently holds the lock, if anyone.
enum Owner {
    /// Nobody holds it.
    Unlocked,
    /// This many readers hold it.
    Reading(NonZeroUsize),
    /// One writer holds it.
    Writing,
}
