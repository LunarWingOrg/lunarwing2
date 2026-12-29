//! Running somebody else's code, such as a waker or a destructor, so that a panic of it leaves
//! nothing undone.
//!
//! The scheduler, the event, the channels and the blocking work all run such code, and each may be
//! left out of the build, so what they share of this is here rather than in any one of them.

use std::{
    mem,
    panic::{AssertUnwindSafe, catch_unwind},
};

/// Runs `first`, and then `second`, even where `first` panics.
///
/// For steps that each run somebody else's code, a waker or a destructor, where one that panics is
/// not to leave the rest undone: a task waiting for a notification that never comes, or a value
/// never dropped. Three steps nest as `run_both(a, || run_both(b, c))`.
///
/// Where `first` panics, `second` runs as that panic unwinds, under `catch_unwind`: a panic of its
/// own is caught there, rather than unwinding out of a drop already unwinding, which would abort
/// the process, and the first panic goes on to the caller. Where `first` does not panic, `second`
/// runs as any call does, and so does a panic of its own. That path costs nothing beyond the two
/// calls, which inline: a channel's send makes it on every message.
#[cfg(feature = "mpmc")]
pub(crate) fn run_both<A, B>(first: A, second: B)
where
    A: FnOnce(),
    B: FnOnce(),
{
    let mut on_unwind = OnUnwind(Some(second));
    first();
    if let Some(second) = on_unwind.0.take() {
        second();
    }
}

/// Drops `value` with every panic its destructor raises contained.
///
/// For a value whose destructor is somebody else's code, and may panic where a panic is to go no
/// further, or would abort the process: the payload of a panic that was caught, above all.
pub(crate) fn dispose<T>(value: T) {
    let Err(payload) = catch_unwind(AssertUnwindSafe(move || drop(value))) else {
        return;
    };
    // A payload whose own destructor panics is leaked rather than dropped a third time: the
    // panic is contained either way, and a chain of destructors that each panic with the next
    // is not one to follow to its end.
    if let Err(payload) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
        mem::forget(payload);
    }
}

/// A step that runs if a panic unwinds past it, unless it was taken out to run before.
///
/// A panic of the step's own is caught, and its payload disposed of: the first panic is the one
/// that goes on to the caller.
#[cfg(feature = "mpmc")]
struct OnUnwind<F>(Option<F>)
where
    F: FnOnce();

#[cfg(feature = "mpmc")]
impl<F> Drop for OnUnwind<F>
where
    F: FnOnce(),
{
    fn drop(&mut self) {
        // Still here only as a panic unwinds: [`run_both`] takes it out to run otherwise.
        if let Some(step) = self.0.take()
            && let Err(panic) = catch_unwind(AssertUnwindSafe(step))
        {
            dispose(panic);
        }
    }
}
