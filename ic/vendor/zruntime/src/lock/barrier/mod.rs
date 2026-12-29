//! A barrier that the tasks of one thread wait at until enough of them have arrived.
//!
//! [`Barrier`] makes a number of tasks wait for each other and releases them together. The
//! [module documentation](super) describes what all the primitives of this module promise.

pub(crate) mod state;

use std::{cell::RefCell, fmt};

use state::State;

use crate::event::Event;

/// A barrier that makes the tasks of one thread wait for each other, without blocking the thread.
///
/// A barrier is made for `n` tasks. Each task that calls [`wait`](Barrier::wait) waits until the
/// `n`-th task arrives. Then all `n` tasks are released together. This is one round, and the
/// barrier is ready for the next round at once, so a single barrier serves tasks that meet over and
/// over.
///
/// Each round has one leader: the task whose arrival completes the round. It is not held up, and
/// its [`BarrierWaitResult`] says so, so that one task can do work that only one task should do
/// after the meeting.
///
/// A barrier made for zero tasks behaves like one made for one task, as with
/// [`std::sync::Barrier`]: every `wait` completes at once, and the task is the leader of its own
/// round.
///
/// The barrier needs no runtime and works under any executor. It stays on the thread that created
/// it: it is neither [`Send`] nor [`Sync`]. Tasks on several threads can meet at a
/// [`sync::lock::Barrier`](crate::sync::lock::Barrier). A task that panics instead of arriving
/// leaves the others waiting for it, and nothing is poisoned. A task that gives up its wait is no
/// longer counted: see [giving up a wait](super#giving-up-a-wait).
///
/// # Example
///
/// Three futures wait for each other. Exactly one of them is the leader:
///
/// ```
/// use futures::{executor::block_on, future::join_all};
/// use zruntime::lock::Barrier;
///
/// let barrier = Barrier::new(3);
///
/// let results = block_on(join_all((0..3).map(|_| barrier.wait())));
///
/// let leaders = results.iter().filter(|result| result.is_leader()).count();
/// assert_eq!(leaders, 1);
/// ```
pub struct Barrier {
    /// How many tasks make a round.
    n: usize,
    state: RefCell<State>,
    /// Where the tasks of a round wait, notified once the round is complete, and the state let go
    /// of.
    tripped: Event,
}

impl Barrier {
    /// Creates a barrier for `n` tasks, with none waiting.
    ///
    /// A barrier for `0` tasks behaves like one for `1`. This is a `const fn`, so a `thread_local!`
    /// can create a barrier at compile time.
    ///
    /// # Example
    ///
    /// ```
    /// use futures::executor::block_on;
    /// use zruntime::lock::Barrier;
    ///
    /// thread_local! {
    ///     static GATE: Barrier = const { Barrier::new(1) };
    /// }
    ///
    /// GATE.with(|gate| assert!(block_on(gate.wait()).is_leader()));
    /// ```
    pub const fn new(n: usize) -> Self {
        Self {
            n,
            state: RefCell::new(State::new()),
            tripped: Event::new(),
        }
    }

    /// Waits for the other tasks of the round to arrive.
    ///
    /// The task arrives when the future is first polled, not when it is created. The future
    /// completes once `n` tasks have arrived, including this one. The `n`-th task to arrive
    /// completes at once. It is the leader of the round, and its [`BarrierWaitResult`] says so. The
    /// other tasks complete when the `n`-th task arrives. The barrier is then ready for the next
    /// round.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after its first poll and before it completes gives up the wait. The task
    /// is no longer counted as arrived, unless the round has completed by then. See
    /// [giving up a wait](super#giving-up-a-wait).
    ///
    /// # Example
    ///
    /// One task drives two waits together. Each wait needs the other to have started:
    ///
    /// ```
    /// use futures::{executor::block_on, future::join};
    /// use zruntime::lock::Barrier;
    ///
    /// let barrier = Barrier::new(2);
    ///
    /// let (first, second) = block_on(join(barrier.wait(), barrier.wait()));
    ///
    /// // One of the two led the round.
    /// assert_ne!(first.is_leader(), second.is_leader());
    /// ```
    pub async fn wait(&self) -> BarrierWaitResult {
        let Some(arrival) = self.arrive() else {
            return BarrierWaitResult::new(true);
        };
        while !arrival.round_is_over() {
            // Nothing else runs on this thread between the check and this, so no trip is missed.
            self.tripped.listen().await;
        }

        BarrierWaitResult::new(false)
    }

    /// Counts a task in, handing back what makes the count good for as long as the task waits, or
    /// `None` where this arrival completes the round, which it then starts the next of.
    ///
    /// A round that is complete releases every task that arrived in it: they are notified once
    /// the state is let go of, and find the round over on their next check.
    fn arrive(&self) -> Option<Arrival<'_>> {
        let Some(round) = self.state.borrow_mut().arrive(self.n) else {
            self.tripped.notify(usize::MAX);

            return None;
        };

        Some(Arrival {
            barrier: self,
            round,
        })
    }
}

impl fmt::Debug for Barrier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let waiting = self.state.borrow().arrived();

        f.debug_struct("Barrier")
            .field("n", &self.n)
            .field("waiting", &waiting)
            .finish()
    }
}

/// The result of waiting at a [`Barrier`]: whether the task led its round.
///
/// Created by [`Barrier::wait`], and by the `wait` of the barrier for several threads,
/// [`sync::lock::Barrier`](crate::sync::lock::Barrier).
pub struct BarrierWaitResult {
    leader: bool,
}

impl BarrierWaitResult {
    pub(crate) fn new(leader: bool) -> Self {
        Self { leader }
    }

    /// Whether this task is the leader of its round.
    ///
    /// The leader is the task whose arrival completed the round, which is the last task to arrive.
    /// Each round has exactly one leader.
    ///
    /// # Example
    ///
    /// ```
    /// use futures::executor::block_on;
    /// use zruntime::lock::Barrier;
    ///
    /// // A barrier for one task completes every round with the task that arrives.
    /// let barrier = Barrier::new(1);
    ///
    /// assert!(block_on(barrier.wait()).is_leader());
    /// ```
    pub fn is_leader(&self) -> bool {
        self.leader
    }
}

impl fmt::Debug for BarrierWaitResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BarrierWaitResult")
            .field("is_leader", &self.leader)
            .finish()
    }
}

/// A task that waits at a [`Barrier`], counted in the round it arrived in for as long as its `wait`
/// future lives, or until that round is complete.
struct Arrival<'a> {
    barrier: &'a Barrier,
    /// The round this task arrived in.
    round: u64,
}

impl Arrival<'_> {
    /// Whether the round this task arrived in has been completed.
    fn round_is_over(&self) -> bool {
        self.barrier.state.borrow().is_over(self.round)
    }
}

impl Drop for Arrival<'_> {
    fn drop(&mut self) {
        self.barrier.state.borrow_mut().withdraw(self.round);
    }
}
