//! What the tests of the event, the channels and the locks share to run in both flavours, the one
//! for the tasks of one thread and the one of `sync`: the macro that writes a test in both, and
//! what lets one put a value that stays on its thread, such as an event for one thread or a
//! listener of one, in a waker, which has to be [`Send`] and [`Sync`].

use std::{
    mem::ManuallyDrop,
    ops::Deref,
    sync::Arc,
    task::{Wake, Waker},
    thread::{self, ThreadId},
};

/// Writes the test that follows once per flavour: a module named after it, holding a `local` and a
/// `sync` test that run its body with what the `local` and the `sync` module of its file import,
/// each from its flavour and under the same names. Both have the attributes of the test.
macro_rules! in_both_flavours {
    ($(#[$attr:meta])* fn $name:ident() $body:block) => {
        mod $name {
            use super::*;

            // Long enough for Miri, which takes seconds over each panic.
            $(#[$attr])*
            #[test]
            #[ntest::timeout(60000)]
            fn local() {
                use local::*;

                $body
            }

            $(#[$attr])*
            #[test]
            #[ntest::timeout(60000)]
            fn sync() {
                use sync::*;

                $body
            }
        }
    };
}

pub(super) use in_both_flavours;

/// A waker that runs `on_wake` each time it is woken, which has to be on this thread.
pub(crate) fn waker_running<F>(on_wake: F) -> Waker
where
    F: Fn() + 'static,
{
    Waker::from(Arc::new(Running(OnThread::new(on_wake))))
}

/// A value that is used, and dropped, on the thread it was made on alone, though it can be handed
/// to any.
///
/// Another thread that uses it, or drops it, panics instead.
pub(crate) struct OnThread<T> {
    /// Dropped by hand, once the drop has checked the thread.
    value: ManuallyDrop<T>,
    thread: ThreadId,
}

// SAFETY: every way to the value, its drop included, checks first that it is on the thread the
// value was made on. So no other thread ever gets to the value, wherever this is sent.
unsafe impl<T> Send for OnThread<T> {}
// SAFETY: as for `Send`: a thread that this is shared with doesn't get to the value either.
unsafe impl<T> Sync for OnThread<T> {}

impl<T> OnThread<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            value: ManuallyDrop::new(value),
            thread: thread::current().id(),
        }
    }

    fn assert_on_its_thread(&self) {
        assert_eq!(
            thread::current().id(),
            self.thread,
            "a value that stays on its thread is used on another"
        );
    }
}

impl<T> Deref for OnThread<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.assert_on_its_thread();

        &self.value
    }
}

impl<T> Drop for OnThread<T> {
    fn drop(&mut self) {
        self.assert_on_its_thread();

        // SAFETY: nothing gets to the value after this, which runs once.
        unsafe { ManuallyDrop::drop(&mut self.value) };
    }
}

/// What a waker made by [`waker_running`] holds.
struct Running<F>(OnThread<F>);

impl<F> Wake for Running<F>
where
    F: Fn() + 'static,
{
    fn wake(self: Arc<Self>) {
        (self.0)();
    }
}
