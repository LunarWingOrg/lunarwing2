//! The queue of an event's listeners.
//!
//! [`List::insert`] puts a listener at the back of the queue, and a notification marks the oldest
//! listeners not notified yet and takes the wakers of the tasks that polled them out. A listener
//! takes its notification by completing, or passes it on by being dropped with it.
//!
//! The list is a slab: a vector of slots, each either holding the entry of one listener or vacant,
//! the vacant ones chained into a list that the next listener takes a slot from before it grows
//! the vector. A listener holds the index of its slot as its key, which is how it finds its entry,
//! and the entries are linked by index into a doubly-linked queue, which is how a listener leaves
//! the queue from wherever it is in it without a walk. The vector never shrinks: an event keeps as
//! many slots as it has had listeners alive at once, for as long as it lives.
//!
//! What the list relies on, and every change made to it keeps:
//!
//! * A slot is freed only by the listener whose key names it, as that listener completes or is
//!   dropped, and the listener lets go of its key as it frees it. So a key never names a slot
//!   another listener has taken since.
//! * The notified entries are a prefix of the queue. [`List::first_waiting`] names the first entry
//!   after them, or nothing where every entry is notified: a notification starts there rather than
//!   walking past the listeners notified already.
//! * [`List::notified`] is the number of notified entries, which is what a counting notification
//!   counts against.
//! * Only an entry still waiting holds a waker: a notification takes it out as it marks the entry.
//!
//! The list wakes, clones and drops no waker. Each of these runs somebody else's code, which may
//! come straight back to the event — to listen, to notify, to drop a listener — and so to the list,
//! which its caller holds at that point. So the list hands out the wakers to be woken and to be
//! dropped, and asks for the clone it is to store, and its caller deals with each of them once it
//! has let go of the list. So nothing but this module's own code runs on a list, none of which
//! panics while the list keeps to what it relies on.

use std::{
    mem,
    panic::{self, AssertUnwindSafe},
    task::Waker,
};

use crate::unwind::dispose;

/// The listeners of one event: their entries, in the slots of a slab, and the queue they form.
#[derive(Default)]
pub(crate) struct List {
    /// Every slot, each holding a listener's entry or vacant.
    slots: Vec<Slot>,
    /// The first of the vacant slots, each of which names the next.
    vacant: Option<usize>,
    /// The newest listener in the queue.
    tail: Option<usize>,
    /// The oldest listener not notified yet: the first after those that are.
    first_waiting: Option<usize>,
    /// How many listeners are in the queue.
    len: usize,
    /// How many of them are notified.
    notified: usize,
}

impl List {
    /// Puts a fresh listener at the back of the queue and hands back the key of its slot.
    pub(crate) fn insert(&mut self) -> usize {
        let entry = Entry {
            prev: self.tail,
            next: None,
            state: State::Waiting(None),
        };
        let key = match self.vacant {
            Some(key) => {
                let Slot::Vacant(next) = mem::replace(&mut self.slots[key], Slot::Occupied(entry))
                else {
                    unreachable!("the chain of vacant slots holds vacant slots only");
                };
                self.vacant = next;

                key
            }
            None => {
                self.slots.push(Slot::Occupied(entry));

                self.slots.len() - 1
            }
        };

        if let Some(tail) = self.tail {
            self.entry_mut(tail).next = Some(key);
        }
        self.tail = Some(key);
        // Behind every listener notified so far, so the first one waiting unless another is.
        if self.first_waiting.is_none() {
            self.first_waiting = Some(key);
        }
        self.len += 1;

        key
    }

    /// Takes a notification for the listener `key` if one reached it, which takes that listener
    /// out of the queue, and stores `waker` for it otherwise.
    ///
    /// A waker is stored as a clone, which is not made here: where one is wanted, the clone is
    /// taken from `clone` if the caller has made it, and asked for otherwise. A waker that would
    /// wake the same task as the one stored is not stored at all.
    pub(crate) fn poll(&mut self, key: usize, waker: &Waker, clone: &mut Option<Waker>) -> Polled {
        let State::Waiting(stored) = &mut self.entry_mut(key).state else {
            // Taken rather than passed on: this listener is the one it was for.
            self.remove(key);

            return Polled::Notified;
        };
        if stored
            .as_ref()
            .is_some_and(|stored| stored.will_wake(waker))
        {
            return Polled::Waiting(None);
        }

        match clone.take() {
            Some(clone) => Polled::Waiting(stored.replace(clone)),
            None => Polled::WantsClone,
        }
    }

    /// Takes the listener `key`, which is being dropped, out of the queue, and passes its
    /// notification on if one reached it, putting the waker that takes in `wakers`.
    ///
    /// The notification is passed on as it was sent: a counting one only if no other listener is
    /// notified at this point, an additional one regardless.
    ///
    /// Hands back the waker that the listener stored, if it did, to be dropped by the caller.
    pub(crate) fn leave(&mut self, key: usize, wakers: &mut Wakers) -> Option<Waker> {
        match self.remove(key) {
            State::Waiting(waker) => waker,
            State::Notified(notification) => {
                self.notify(1, notification, wakers);

                None
            }
        }
    }

    /// Sends `notification` to `n` listeners and hands back how many it reached, putting the
    /// wakers it takes out of their entries in `wakers`, to be woken by the caller.
    ///
    /// A counting notification counts the listeners notified already towards `n`, and an
    /// additional one does not. Either reaches the oldest listeners not notified yet.
    pub(crate) fn notify(
        &mut self,
        n: usize,
        notification: Notification,
        wakers: &mut Wakers,
    ) -> usize {
        let wanted = match notification {
            Notification::Counting => n.saturating_sub(self.notified),
            Notification::Additional => n,
        };

        let mut reached = 0;
        while reached < wanted {
            let Some(key) = self.first_waiting else {
                break;
            };
            let entry = self.entry_mut(key);
            let next = entry.next;
            let State::Waiting(waker) =
                mem::replace(&mut entry.state, State::Notified(notification))
            else {
                unreachable!("every entry from the first one waiting onwards is waiting");
            };
            self.first_waiting = next;
            if let Some(waker) = waker {
                wakers.push(waker);
            }
            reached += 1;
        }
        self.notified += reached;

        reached
    }

    /// Whether `notification`, sent to `n` listeners, would reach any of them.
    pub(crate) fn would_reach(&self, n: usize, notification: Notification) -> bool {
        self.first_waiting.is_some()
            && match notification {
                // Counts the listeners notified already, against `n`.
                Notification::Counting => self.notified < n,
                Notification::Additional => n > 0,
            }
    }

    /// Whether a notification has reached the listener `key`.
    pub(crate) fn is_notified(&self, key: usize) -> bool {
        matches!(self.entry(key).state, State::Notified(_))
    }

    /// How many listeners are in the queue.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// How many of the listeners in the queue are notified.
    pub(crate) fn notified(&self) -> usize {
        self.notified
    }

    /// How many slots the queue has, vacant ones included.
    #[cfg(test)]
    pub(crate) fn slots(&self) -> usize {
        self.slots.len()
    }

    /// Takes the listener `key` out of the queue and frees its slot, handing back the state it
    /// was in.
    fn remove(&mut self, key: usize) -> State {
        let Slot::Occupied(entry) = mem::replace(&mut self.slots[key], Slot::Vacant(self.vacant))
        else {
            unreachable!("a listener's key names a slot holding its entry");
        };
        self.vacant = Some(key);

        if let Some(prev) = entry.prev {
            self.entry_mut(prev).next = entry.next;
        }
        match entry.next {
            Some(next) => self.entry_mut(next).prev = entry.prev,
            None => self.tail = entry.prev,
        }
        // An entry behind it is waiting too, where there is one: notified entries are a prefix.
        if self.first_waiting == Some(key) {
            self.first_waiting = entry.next;
        }
        self.len -= 1;
        if let State::Notified(_) = entry.state {
            self.notified -= 1;
        }

        entry.state
    }

    /// The entry of the listener `key`.
    fn entry(&self, key: usize) -> &Entry {
        match &self.slots[key] {
            Slot::Occupied(entry) => entry,
            Slot::Vacant(_) => unreachable!("a listener's key names a slot holding its entry"),
        }
    }

    /// The entry of the listener `key`, to be changed.
    fn entry_mut(&mut self, key: usize) -> &mut Entry {
        match &mut self.slots[key] {
            Slot::Occupied(entry) => entry,
            Slot::Vacant(_) => unreachable!("a listener's key names a slot holding its entry"),
        }
    }
}

/// The kind of notification that reached a listener, and so the kind it passes on if dropped.
#[derive(Clone, Copy)]
pub(crate) enum Notification {
    /// Sent by an event's `notify`, which counts the listeners notified already.
    Counting,
    /// Sent by an event's `notify_additional`, which does not.
    Additional,
}

/// What a poll of a listener found.
pub(crate) enum Polled {
    /// A notification had reached the listener, which has left the queue with it.
    Notified,
    /// None had, and the listener's waker is stored, with the one it replaced, if any, to be
    /// dropped by the caller.
    Waiting(Option<Waker>),
    /// None had, and the poll's waker is to be stored, for which a clone of it is wanted.
    WantsClone,
}

/// The wakers a notification took out of the list, to be woken once the list is let go of.
///
/// The first is held apart from the rest, so that a notification waking one task, which is most
/// of them, allocates nothing.
#[derive(Default)]
pub(crate) struct Wakers {
    /// The waker taken first, if any.
    first: Option<Waker>,
    /// Those taken after it, oldest first.
    rest: Vec<Waker>,
}

impl Wakers {
    /// Wakes each waker, in the order they were kept, every one of them even where one before it
    /// panics.
    ///
    /// Each waker's entry is marked notified already, so one left unwoken would leave its task
    /// waiting for a notification that has come and gone. The first panic is raised again once
    /// every waker has been woken. The payload of any after it is disposed of: dropped with a panic
    /// of its own destructor caught, as that would otherwise escape the loop, past the wakers still
    /// to wake.
    pub(crate) fn wake(self) {
        let mut first_panic = None;
        for waker in self.first.into_iter().chain(self.rest) {
            if let Err(panic) = panic::catch_unwind(AssertUnwindSafe(|| waker.wake())) {
                match first_panic {
                    None => first_panic = Some(panic),
                    Some(_) => dispose(panic),
                }
            }
        }

        if let Some(panic) = first_panic {
            panic::resume_unwind(panic);
        }
    }

    /// Keeps `waker`, to be woken after those kept before it.
    fn push(&mut self, waker: Waker) {
        match self.first {
            None => self.first = Some(waker),
            Some(_) => self.rest.push(waker),
        }
    }
}

/// One slot of a [`List`].
enum Slot {
    /// The slot of a listener in the queue.
    Occupied(Entry),
    /// A slot nobody holds, and the vacant slot after it, if any.
    Vacant(Option<usize>),
}

/// A listener's place in the queue, and whether a notification has reached it.
struct Entry {
    /// The listener in front of this one.
    prev: Option<usize>,
    /// The listener behind this one.
    next: Option<usize>,
    /// Whether a notification has reached the listener.
    state: State,
}

/// Whether a notification has reached a listener.
enum State {
    /// None has: the listener waits, with the waker of its latest poll if it has been polled.
    Waiting(Option<Waker>),
    /// One has, and is the listener's until it completes or is dropped.
    Notified(Notification),
}
