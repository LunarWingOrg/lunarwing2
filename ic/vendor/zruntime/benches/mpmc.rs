//! What an `mpmc` channel costs on a single thread, every id a different shape of use of one
//! channel of `u64`s. They are the single-thread rows of the table in the "Performance" section of
//! the `sync::mpmc` module's documentation, which times the channel against async-channel and
//! tokio's `mpsc`, kept here as regression checks of this channel alone: the comparison needs those
//! two crates, which this one does not depend on. The rows of threads, and the ids that run the
//! same rounds as tasks on a runtime, are timed in `contention.rs`, as only the clock can measure
//! them.
//!
//! The ids of the `mpmc` group time the channel of `zruntime::sync`, which threads can share, and
//! those of the `mpmc-local` group the one for the tasks of one thread.
//!
//! `mpmc` needs no runtime, so the ids drive their futures with the `block_on` of `futures`, not
//! `zruntime::block_on`. Every id sends one message and receives it before it is timed, so that
//! what the channel allocates lazily on its first use is allocated by then.
//!
//! A timed call of a `ping-*` id runs [`PINGS`] pairs, and its throughput is in messages.
//! CodSpeed's CPU simulation times a single call of each id, which starts with nothing in the
//! simulated cache. A call of one pair, a few hundred instructions, would cost mostly the cache
//! lines it touches, and move with where they lie, as where the stack starts moves with the size of
//! the environment. A call of many pays for those lines once, and costs what its instructions do.
//! The `burst-*` ids are long enough as they are.
//!
//! - `ping-bounded1` times one `send(..).await` and one `recv().await` on a channel with room for
//!   one message, with one `block_on` around the pair: the uncontended path, and so the cost of a
//!   channel whose receivers keep up with its senders. The message is received before the next is
//!   sent, so no send finds the channel full, no receive finds it empty, and nothing waits. Every
//!   notification reaches nobody: the two that a send makes to the receivers waiting for a message,
//!   and the one that a receive makes to the senders waiting for room. Each finds that nobody
//!   listens with one look at its event, an atomic one for the channel of `zruntime::sync`, and
//!   takes no lock.
//! - `ping-unbounded` times the same pair on an unbounded channel. It differs from `ping-bounded1`
//!   in one notification: an unbounded channel has no sender waiting for room, so a receive from it
//!   makes none, where a receive from a bounded one looks for a sender to tell.
//! - `burst-bounded1024` and `burst-unbounded` time 1024 `try_send`s and then as many `try_recv`s,
//!   with no `block_on` and no future: the channel's queue and the bookkeeping around it, with
//!   nothing to wait for. The bounded channel has room for all 1024. The throughput is in messages.

use std::hint::black_box;

use criterion::{
    BenchmarkGroup, Criterion, Throughput, criterion_group, criterion_main, measurement::WallTime,
};
use flavours::in_both_flavours;
use futures::executor::block_on;

#[path = "common/channel.rs"]
mod channel;
#[path = "common/flavours.rs"]
mod flavours;

/// Times every id on the channel that threads can share, one after the other, in one group.
fn channel_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("mpmc");

    let new = channel::sync::new;
    sync::ping(&mut group, "ping-bounded1", new(Some(1)));
    sync::ping(&mut group, "ping-unbounded", new(None));
    sync::burst(&mut group, "burst-bounded1024", new(Some(BURST as usize)));
    sync::burst(&mut group, "burst-unbounded", new(None));

    group.finish();
}

/// Times every id on the channel for the tasks of one thread, one after the other, in one group.
fn local_channel_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("mpmc-local");

    let new = channel::local::new;
    local::ping(&mut group, "ping-bounded1", new(Some(1)));
    local::ping(&mut group, "ping-unbounded", new(None));
    local::burst(&mut group, "burst-bounded1024", new(Some(BURST as usize)));
    local::burst(&mut group, "burst-unbounded", new(None));

    group.finish();
}

in_both_flavours! {
    /// Times sending one message and receiving it, [`PINGS`] times, on a channel, all on a single
    /// thread.
    pub fn ping(
        group: &mut BenchmarkGroup<'_, WallTime>,
        id: &str,
        (s, r): (flavour::mpmc::Sender<u64>, flavour::mpmc::Receiver<u64>),
    ) {
        group.throughput(Throughput::Elements(PINGS));

        let mut n = 0u64;
        group.bench_function(id, |b| {
            b.iter(|| {
                for _ in 0..PINGS {
                    block_on(async {
                        s.send(n).await.unwrap();
                        assert_eq!(r.recv().await.unwrap(), n);
                    });
                    n += 1;
                }
            })
        });
    }

    /// Times sending [`BURST`] messages with `try_send` and then receiving them with `try_recv`, on
    /// a channel with room for all of them, all on a single thread.
    pub fn burst(
        group: &mut BenchmarkGroup<'_, WallTime>,
        id: &str,
        (s, r): (flavour::mpmc::Sender<u64>, flavour::mpmc::Receiver<u64>),
    ) {
        group.throughput(Throughput::Elements(BURST));

        group.bench_function(id, |b| {
            b.iter(|| {
                for i in 0..BURST {
                    s.try_send(i).unwrap();
                }
                for _ in 0..BURST {
                    black_box(r.try_recv().unwrap());
                }
            })
        });
    }
}

/// How many messages the `burst-*` ids send, and then receive.
const BURST: u64 = 1024;

/// How many times a timed call of a `ping-*` id sends a message and receives it: enough that the
/// call costs what its instructions do, rather than the cache lines it touches (see the module
/// documentation).
const PINGS: u64 = 100;

criterion_group!(benches, channel_benches, local_channel_benches);
criterion_main!(benches);
