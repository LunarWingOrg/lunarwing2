//! The `mpmc` channels of `u64`s that the `mpmc` and `contention` benchmarks time, in both
//! flavours.

use std::num::NonZeroUsize;

use futures::executor::block_on;

use crate::flavours::in_both_flavours;

in_both_flavours! {
    /// A channel with room for `cap` messages, or an unbounded one if `cap` is `None`.
    ///
    /// One message is sent through it and received before it is handed back, so that whatever the
    /// channel allocates lazily on its first use is allocated before any measurement starts.
    pub fn new(cap: Option<usize>) -> (flavour::mpmc::Sender<u64>, flavour::mpmc::Receiver<u64>) {
        let (s, r) = match cap {
            Some(cap) => flavour::mpmc::bounded(NonZeroUsize::new(cap).unwrap()),
            None => flavour::mpmc::unbounded(),
        };
        block_on(async {
            s.send(0).await.unwrap();
            r.recv().await.unwrap();
        });

        (s, r)
    }
}
