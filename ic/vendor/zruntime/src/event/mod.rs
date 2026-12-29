//! A notification that the tasks of one thread wait for.
//!
//! An [`Event`] keeps a queue of listeners, oldest first. [`Event::listen`] puts one at the back
//! and hands it out as an [`EventListener`], a future that completes once a notification reaches
//! it; [`Event::notify`] and [`Event::notify_additional`] mark the oldest listeners not notified
//! yet and wake the tasks that polled them.
//!
//! The queue is a [`List`], in which the event of [`crate::sync`] keeps its listeners as well. That
//! one shares the list between threads, behind a mutex. This one shares it between the event and
//! its listeners on one thread, in an `Rc` and a `RefCell`: nothing runs on that thread between a
//! caller's check of the condition it waits for and its `listen`, so this event needs none of what
//! keeps the other from missing a listener that another thread takes.
//!
//! No waker is woken, cloned or dropped while the list is borrowed, as the documentation of the
//! list asks. So nothing but the code of the list and of this module runs meanwhile, and no borrow
//! ever finds the list borrowed already.

pub(crate) mod list;

use std::{
    cell::{OnceCell, RefCell},
    fmt,
    future::Future,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use list::{List, Notification, Polled, Wakers};

/// A notification that the tasks of one thread can wait for.
///
/// A task that waits for a condition to change, such as a lock being released or a queue getting
/// room, calls [`Event::listen`] and awaits the [`EventListener`] it gets. Whoever changes the
/// condition notifies the event, which wakes the tasks that are listening.
///
/// An event carries no value and knows nothing about the condition. It only reports that something
/// changed.
///
/// An event and its listeners stay on the thread that the event was created on: they are neither
/// [`Send`] nor [`Sync`]. So they need no lock and no atomic operation of their own, which makes
/// them cheaper than [`sync::Event`](crate::sync::Event), the event for tasks on several threads.
///
/// An event needs no runtime. It works under any executor that runs the tasks on the event's
/// thread. It can be notified from inside a task or from outside one. An [`EventListener`] is a
/// plain [`Future`]. A notification wakes the task that polled it last.
///
/// # Check, then listen
///
/// A notification reaches only the listeners that exist when it is sent. It is not kept for
/// listeners created later. So a task that finds the condition not met creates its listener before
/// it does anything else, and awaits it:
///
/// * Nothing else runs on the thread between the check and the call to [`Event::listen`], so no
///   change goes unheard.
/// * That holds only if there is no `await` between the two. While a task waits at an `await`,
///   another task can change the condition and notify the event, and the first task then waits for
///   a notification that has come and gone. A task that has to await something in between creates
///   its listener first and checks afterwards.
///
/// # Which listeners are notified
///
/// Listeners are notified oldest first. A listener counts as notified from the moment a
/// notification reaches it until it completes or is dropped.
///
/// * [`Event::notify`] counts the listeners that are already notified. `notify(n)` notifies
///   listeners until at least `n` are notified, so calling `notify(1)` twice in a row notifies one
///   listener, not two. Use it when only one waiter can act on the change, such as a lock that only
///   one task can take.
/// * [`Event::notify_additional`] ignores that count. `notify_additional(n)` notifies `n` more
///   listeners. Use it when `n` more waiters can act on the change, such as a queue that gained `n`
///   items.
///
/// `notify(usize::MAX)` notifies every listener.
///
/// A listener that is dropped after it was notified passes its notification on. See
/// [`EventListener`].
///
/// # Wakers
///
/// The event records a notification before it wakes any task. So a waker can call back into the
/// same event from `wake`: it can notify the event, listen to it or drop one of its listeners.
///
/// # Example
///
/// One task raises a flag and another waits for it. The example runs them with `block_on` from the
/// `futures` crate, but any executor works:
///
/// ```
/// use std::cell::Cell;
///
/// use futures::{executor::block_on, future::join};
/// use zruntime::Event;
///
/// /// A flag that is raised once, and the event that announces it.
/// #[derive(Default)]
/// struct Flag {
///     raised: Cell<bool>,
///     event: Event,
/// }
///
/// let flag = Flag::default();
///
/// let wait = async {
///     // Nothing runs between the check and `listen`, so no change goes unheard.
///     if !flag.raised.get() {
///         flag.event.listen().await;
///     }
///     assert!(flag.raised.get());
/// };
/// let raise = async {
///     flag.raised.set(true);
///     flag.event.notify(usize::MAX);
/// };
///
/// block_on(join(wait, raise));
/// ```
pub struct Event {
    /// The listeners, which the event shares with each of them, brought into being by the first
    /// `listen`.
    list: OnceCell<Rc<RefCell<List>>>,
}

impl Event {
    /// Creates an event with no listeners.
    ///
    /// This is a `const fn` and does not allocate, so an event can live in a `thread_local!`
    /// without costing anything until it is used.
    pub const fn new() -> Self {
        Self {
            list: OnceCell::new(),
        }
    }

    /// Creates a listener that completes when a notification reaches it.
    ///
    /// The listener is in the event's queue when this returns. Every notification sent from then on
    /// can reach it, even if it has not been polled yet.
    ///
    /// See [check, then listen](Event#check-then-listen) for how to miss no notification.
    pub fn listen(&self) -> EventListener {
        let list = self.list.get_or_init(Rc::default);
        let key = list.borrow_mut().insert();

        EventListener {
            list: list.clone(),
            key: Some(key),
        }
    }

    /// Notifies the oldest listeners that are not notified yet, until at least `n` are notified.
    ///
    /// Listeners that were notified earlier count towards `n` until they complete or are dropped.
    /// So this notifies nobody if `n` listeners are notified already, and `notify(usize::MAX)`
    /// notifies every listener. It stops early if there are no more listeners to notify.
    ///
    /// Wakes the task that last polled each listener it notifies.
    ///
    /// Returns the number of listeners this call notified.
    ///
    /// # Panics
    ///
    /// If a waker panics, the tasks of the other notified listeners are still woken. The first
    /// panic is then raised from this call.
    ///
    /// # Example
    ///
    /// ```
    /// use std::{
    ///     future::Future,
    ///     pin::Pin,
    ///     task::{Context, Waker},
    /// };
    ///
    /// use zruntime::Event;
    ///
    /// let event = Event::new();
    /// let mut first = event.listen();
    /// let mut second = event.listen();
    /// // Poll the listeners by hand, with a waker that does nothing.
    /// let mut cx = Context::from_waker(Waker::noop());
    ///
    /// assert_eq!(event.notify(1), 1);
    /// // The first listener is still notified, so `notify(1)` notifies nobody.
    /// assert_eq!(event.notify(1), 0);
    ///
    /// assert!(Pin::new(&mut first).poll(&mut cx).is_ready());
    /// assert!(Pin::new(&mut second).poll(&mut cx).is_pending());
    /// // The first listener has completed and no longer counts, so this notifies the second.
    /// assert_eq!(event.notify(1), 1);
    /// assert!(Pin::new(&mut second).poll(&mut cx).is_ready());
    /// ```
    pub fn notify(&self, n: usize) -> usize {
        self.send(n, Notification::Counting)
    }

    /// Notifies up to `n` more listeners, whether or not other listeners are notified already.
    ///
    /// These are the `n` oldest listeners that are not notified yet, or all of them if there are
    /// fewer. Wakes the task that last polled each listener it notifies.
    ///
    /// Returns the number of listeners this call notified.
    ///
    /// # Panics
    ///
    /// If a waker panics, the tasks of the other notified listeners are still woken. The first
    /// panic is then raised from this call.
    ///
    /// # Example
    ///
    /// ```
    /// use std::{
    ///     future::Future,
    ///     pin::Pin,
    ///     task::{Context, Waker},
    /// };
    ///
    /// use zruntime::Event;
    ///
    /// let event = Event::new();
    /// let mut first = event.listen();
    /// let mut second = event.listen();
    /// // Poll the listeners by hand, with a waker that does nothing.
    /// let mut cx = Context::from_waker(Waker::noop());
    ///
    /// assert_eq!(event.notify(1), 1);
    /// // There is one more thing to act on, so notify one more listener.
    /// assert_eq!(event.notify_additional(1), 1);
    ///
    /// assert!(Pin::new(&mut first).poll(&mut cx).is_ready());
    /// assert!(Pin::new(&mut second).poll(&mut cx).is_ready());
    /// ```
    pub fn notify_additional(&self, n: usize) -> usize {
        self.send(n, Notification::Additional)
    }

    /// How many slots the queue of this event has, vacant ones included, or `None` before
    /// anything allocated the queue.
    #[cfg(test)]
    pub(crate) fn slots(&self) -> Option<usize> {
        self.list.get().map(|list| list.borrow().slots())
    }

    /// Sends `notification` to `n` listeners, as [`List::notify`] counts them, and hands back how
    /// many it reached.
    ///
    /// Inlined into each notification, so that one that reaches nobody, as most of those that a
    /// lock or a channel sends do, costs a look at the list and no part of what waking a task
    /// does, which [`send`] keeps out of line.
    #[inline]
    fn send(&self, n: usize, notification: Notification) -> usize {
        let Some(list) = self.list.get() else {
            return 0;
        };
        if !list.borrow().would_reach(n, notification) {
            return 0;
        }

        send(list, n, notification)
    }
}

impl Default for Event {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (listeners, notified) = match self.list.get() {
            Some(list) => {
                let list = list.borrow();

                (list.len(), list.notified())
            }
            None => (0, 0),
        };

        f.debug_struct("Event")
            .field("listeners", &listeners)
            .field("notified", &notified)
            .finish()
    }
}

/// A listener to an [`Event`]. It completes when a notification reaches it.
///
/// [`Event::listen`] creates one and puts it at the back of the event's queue. Every notification
/// sent from then on can reach it, even if it has not been polled yet.
///
/// A notification that reaches the listener wakes the task that polled it last, and the listener
/// completes on its next poll. Polling it again after it completed returns `Ready` at once.
///
/// A listener stays on the thread of its event: it is neither [`Send`] nor [`Sync`]. The listener
/// that can be polled on any thread is [`sync::EventListener`](crate::sync::EventListener).
///
/// # Dropping a listener
///
/// Dropping a listener removes it from the queue. If the listener was notified but had not
/// completed, it passes its notification on to the next listener:
///
/// * If [`Event::notify`] sent the notification, the next listener gets it only if no other
///   listener is notified at that point.
/// * If [`Event::notify_additional`] sent it, the next listener always gets it.
///
/// Passing a notification on wakes the next listener's task, so a waker that panics can make the
/// drop panic.
///
/// # Outliving the event
///
/// A listener can outlive its [`Event`]. Dropping the event notifies nobody. A listener that was
/// notified before that still completes. One that was not stays pending, unless a notified listener
/// passes its notification on to it when dropped.
pub struct EventListener {
    /// The queue of the event, kept alive by the listener as much as by the event.
    list: Rc<RefCell<List>>,
    /// The slot of this listener's entry in the list, until it has completed.
    key: Option<usize>,
}

impl Future for EventListener {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let Some(key) = this.key else {
            return Poll::Ready(());
        };

        // The waker to store, cloned with the list let go of: a waker's clone is somebody else's
        // code, which may come back to this event. Only a listener whose stored waker would not
        // wake the same task needs one, which only the list can tell, so the clone is made once
        // the list has said so, and the list looked at a second time with it in hand. Nothing but
        // a notification can have changed this listener's entry in between: nobody else polls it.
        // A clone left unused is dropped as this returns, clear of the list too.
        let mut clone = None;
        let mut polled = this.list.borrow_mut().poll(key, cx.waker(), &mut clone);
        if let Polled::WantsClone = polled {
            clone = Some(cx.waker().clone());
            polled = this.list.borrow_mut().poll(key, cx.waker(), &mut clone);
        }

        match polled {
            Polled::Notified => {
                this.key = None;

                Poll::Ready(())
            }
            // The waker that was replaced, if any, is dropped as this returns, clear of the list:
            // that can drop a task, whose future may hold a listener of this event.
            Polled::Waiting(_) => Poll::Pending,
            Polled::WantsClone => {
                unreachable!("a second look, with a clone in hand, never asks for one")
            }
        }
    }
}

impl Drop for EventListener {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };

        let mut wakers = Wakers::default();
        // The waker that the listener stored, if any, is dropped as this returns, and so clear of
        // the list: that can drop a task, whose future may hold a listener of this event. A wake
        // may come back to this event as well.
        let _stored = self.list.borrow_mut().leave(key, &mut wakers);
        wakers.wake();
    }
}

impl fmt::Debug for EventListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A listener that completed was notified before it did.
        let notified = self
            .key
            .is_none_or(|key| self.list.borrow().is_notified(key));

        f.debug_struct("EventListener")
            .field("notified", &notified)
            .finish()
    }
}

/// Sends `notification` to `n` of the listeners in `list`, as [`List::notify`] counts them, and
/// hands back how many it reached, once it has woken the tasks they were polled by.
///
/// Kept out of line: the registers it saves and the room it takes on the stack would otherwise
/// come with every notification, the ones that reach nobody included.
#[inline(never)]
fn send(list: &RefCell<List>, n: usize, notification: Notification) -> usize {
    let mut wakers = Wakers::default();
    let notified = list.borrow_mut().notify(n, notification, &mut wakers);
    // Clear of the list: a wake is somebody else's code, which may come back to this event.
    wakers.wake();

    notified
}
