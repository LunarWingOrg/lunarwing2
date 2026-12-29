//! Who has arrived at a barrier, whether the tasks that meet there are on one thread or on several.

/// What every `wait` at a barrier decides on.
///
/// A barrier holds it for the few instructions that check and update it, never across an await, nor
/// as it wakes the tasks of a round.
pub(crate) struct State {
    /// The tasks that have arrived in the current round and wait for it to be complete.
    arrived: usize,
    /// How many rounds have been completed, which is what names the current one.
    round: u64,
}

impl State {
    /// The state of a barrier that no task has arrived at.
    pub(crate) const fn new() -> Self {
        Self {
            arrived: 0,
            round: 0,
        }
    }

    /// Counts a task in at a barrier for `n` tasks.
    ///
    /// Returns the round it is to wait for, or `None` where its arrival completes the round, which
    /// starts the next: the caller is to wake every task that waits then.
    pub(crate) fn arrive(&mut self, n: usize) -> Option<u64> {
        // Cannot overflow: the count stays below `n` between arrivals, and `n` is a `usize`.
        self.arrived += 1;
        if self.arrived < n {
            return Some(self.round);
        }
        self.arrived = 0;
        // Cannot overflow: at one round a nanosecond, a `u64` lasts for centuries.
        self.round += 1;

        None
    }

    /// Whether `round`, in which a task arrived, has been completed.
    pub(crate) fn is_over(&self, round: u64) -> bool {
        self.round != round
    }

    /// Takes back the arrival of a task in `round`, which gives up its wait.
    ///
    /// A round that is complete is over for everyone in it, and counts no one any more, so the
    /// count is taken back only where the round is still the current one: a `wait` dropped before
    /// its round was completed leaves the barrier needing the arrival it had made, and one dropped
    /// after leaves the next round's count alone. Nobody waits for the count to fall, so there is
    /// no one to wake.
    pub(crate) fn withdraw(&mut self, round: u64) {
        if self.is_over(round) {
            return;
        }
        // Counted in this round, which has not been completed since, so the count includes the
        // task.
        self.arrived -= 1;
    }

    /// How many tasks have arrived in the current round.
    pub(crate) fn arrived(&self) -> usize {
        self.arrived
    }
}
