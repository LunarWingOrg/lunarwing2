//! What an `mpmc` channel and a `lock::Mutex` cost between threads that wait for each other, and
//! between the tasks of a runtime: the ids of the groups of `mpmc.rs` and `event.rs` that run on
//! several threads, or on a runtime. They are kept apart from those groups' other ids because only
//! the clock can measure them: their threads wait for each other in the kernel, as a runtime waits
//! on its reactor at every turn, which CodSpeed's CPU simulation leaves out, and the thread ids
//! time their rounds themselves, which the simulation's harness does not run at all.
//!
//! The ids of the `mpmc` and `event` groups time the channel and the mutex of `zruntime::sync`,
//! which threads can share, and those of the `mpmc-local` and `event-local` groups the ones for the
//! tasks of one thread, which so have the ids of tasks alone.
//!
//! Every thread runs its whole round inside one `block_on` of `futures`, not one per operation.
//! The threads are spawned once per id and kept alive for every sample: a pair of barriers starts a
//! round and waits for it to end, and only the time between the two is measured, so spawning and
//! joining the threads is never counted. Each thread is pinned to a CPU of its own, and they start
//! each round together, so that every process measures the same placement of the threads and the
//! same contention from the start of a round on (see `common/crew.rs`).
//!
//! The thread ids are the thread rows of the table in the "Performance" section of the `sync::mpmc`
//! module's documentation, as `mpmc.rs` tells. In a round each sender sends [`MESSAGES`] messages,
//! and the receivers between them receive exactly as many as the senders send, each an equal share,
//! so a round leaves the channel empty and the next starts as this one did. The throughput is in
//! messages per round.
//!
//! - `spsc-cap16` and `spsc-cap1024`: one sender thread and one receiver thread, on a channel with
//!   room for 16 messages and for 1024.
//! - `mpsc-4to1-cap16`: four sender threads and one receiver thread, with room for 16.
//! - `mpmc-4to4-cap16` and `mpmc-4to4-unbounded`: four sender threads and four receiver threads,
//!   with room for 16 and without a limit.
//!
//! `spsc-cap16` and `mpsc-4to1-cap16` mostly measure how long the operating system takes to wake a
//! parked thread. With room for 16 messages the channel is small enough that the side that is ahead
//! fills or drains it and waits for the other, and each such `Pending` costs tens of microseconds
//! of wake latency, in which the channel's own cost is lost. A change in either points at a change
//! in how often a side has to wait, not necessarily at a change in how much a send or a receive
//! costs.
//!
//! The task ids run the same rounds as tasks, rather than threads, on a `zruntime::LocalRuntime`
//! that each group makes once, before the first of them, where the comparison used a tokio runtime
//! of four workers. Each iteration spawns the sender and receiver tasks with `runtime.spawn`, in
//! one `block_on` of the runtime, and awaits every one of them. The channel has room for 16
//! messages. A local runtime is single-threaded, so these measure the channel and the runtime's
//! task wakes with no thread parking at all; what reaches the kernel is the runtime's wait on its
//! reactor, at every turn of its `block_on`.
//!
//! - `tasks-mpsc-4to1-cap16`: four sender tasks and one receiver task.
//! - `tasks-mpmc-4to4-cap16`: four sender tasks and four receiver tasks.
//!
//! `mutex/4-threads` times zruntime's own `lock::Mutex` — built on an `Event`, which a release
//! notifies once, to wake one waiter — taken and released 1000 times by each of four threads in a
//! round, a contended lock under real cross-thread wakes. `mutex/4-tasks` times it taken as often
//! by each of four tasks of a `zruntime::LocalRuntime`, each of which holds it while it yields to
//! the others: a contended lock whose waiters are woken on the thread that releases it.

use std::{future::poll_fn, hint::black_box, rc::Rc, sync::Arc, task::Poll};

use crew::{Crew, Round};
use criterion::{
    BenchmarkGroup, Criterion, Throughput, criterion_group, criterion_main, measurement::WallTime,
};
use flavours::in_both_flavours;
use futures::executor::block_on;
use zruntime::LocalRuntime;

#[path = "common/channel.rs"]
mod channel;
#[path = "common/cpus.rs"]
mod cpus;
#[path = "common/crew.rs"]
mod crew;
#[path = "common/flavours.rs"]
mod flavours;

/// Times every id of the channel that threads can share, one after the other, in one group.
fn channel_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("mpmc");
    // A round takes milliseconds, and that of `mpsc-4to1-cap16` about half a second on four
    // cores, so these take fewer samples than criterion's default.
    group.sample_size(10);

    let crews = vec![
        bench_threads(&mut group, "spsc-cap16", 1, 1, Some(16)),
        bench_threads(&mut group, "spsc-cap1024", 1, 1, Some(1024)),
        bench_threads(&mut group, "mpsc-4to1-cap16", 4, 1, Some(16)),
        bench_threads(&mut group, "mpmc-4to4-cap16", 4, 4, Some(16)),
        bench_threads(&mut group, "mpmc-4to4-unbounded", 4, 4, None),
    ];

    let runtime = LocalRuntime::new().unwrap();
    let new = || channel::sync::new(Some(16));
    sync::bench_tasks(&mut group, &runtime, "tasks-mpsc-4to1-cap16", 4, 1, new());
    sync::bench_tasks(&mut group, &runtime, "tasks-mpmc-4to4-cap16", 4, 4, new());

    group.finish();

    for crew in crews {
        crew.join();
    }
}

/// Times every id of the channel for the tasks of one thread, one after the other, in one group.
fn local_channel_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("mpmc-local");
    group.sample_size(10);

    let runtime = LocalRuntime::new().unwrap();
    let new = || channel::local::new(Some(16));
    local::bench_tasks(&mut group, &runtime, "tasks-mpsc-4to1-cap16", 4, 1, new());
    local::bench_tasks(&mut group, &runtime, "tasks-mpmc-4to4-cap16", 4, 4, new());

    group.finish();
}

/// Times rounds of `senders` threads sending [`MESSAGES`] messages each to `receivers` threads
/// receiving them, on a channel of capacity `cap` (unbounded if `None`), one `block_on` per thread
/// per round. Returns the threads, still parked, for the caller to join once it has timed whatever
/// else it has.
fn bench_threads(
    group: &mut BenchmarkGroup<'_, WallTime>,
    id: &str,
    senders: usize,
    receivers: usize,
    cap: Option<usize>,
) -> Crew {
    let share = receiver_share(senders, receivers);
    group.throughput(Throughput::Elements(senders as u64 * MESSAGES));

    let (s, r) = channel::sync::new(cap);
    let sender_rounds = (0..senders).map(|_| {
        let s = s.clone();
        Box::new(move || block_on(sync::send_n(&s, MESSAGES))) as Round
    });
    let receiver_rounds = (0..receivers).map(|_| {
        let r = r.clone();
        Box::new(move || block_on(sync::recv_n(&r, share))) as Round
    });
    let crew = Crew::spawn(sender_rounds.chain(receiver_rounds));

    group.bench_function(id, |b| b.iter_custom(|iters| crew.time(iters)));

    crew
}

in_both_flavours! {
    /// Times rounds of `senders` tasks sending [`MESSAGES`] messages each to `receivers` tasks
    /// receiving them, on the channel of `s` and `r`, spawned on `runtime` by a `block_on` of it
    /// that awaits them all.
    ///
    /// The endpoints are moved into the tasks and handed back by them, so that the channel is never
    /// closed between rounds and no round clones an endpoint.
    pub fn bench_tasks(
        group: &mut BenchmarkGroup<'_, WallTime>,
        runtime: &LocalRuntime,
        id: &str,
        senders: usize,
        receivers: usize,
        (s, r): (flavour::mpmc::Sender<u64>, flavour::mpmc::Receiver<u64>),
    ) {
        let share = receiver_share(senders, receivers);
        group.throughput(Throughput::Elements(senders as u64 * MESSAGES));

        let mut idle_senders: Vec<_> = (0..senders).map(|_| s.clone()).collect();
        let mut idle_receivers: Vec<_> = (0..receivers).map(|_| r.clone()).collect();

        group.bench_function(id, |b| {
            b.iter(|| {
                runtime.block_on(async {
                    let sender_tasks: Vec<_> = idle_senders
                        .drain(..)
                        .map(|s| {
                            runtime.spawn("sender", async move {
                                send_n(&s, MESSAGES).await;
                                s
                            })
                        })
                        .collect();
                    let receiver_tasks: Vec<_> = idle_receivers
                        .drain(..)
                        .map(|r| {
                            runtime.spawn("receiver", async move {
                                recv_n(&r, share).await;
                                r
                            })
                        })
                        .collect();

                    for task in sender_tasks {
                        idle_senders.push(task.await.unwrap());
                    }
                    for task in receiver_tasks {
                        idle_receivers.push(task.await.unwrap());
                    }
                })
            })
        });
    }

    /// Times a mutex taken and released [`MUTEX_ROUNDS`] times by each of [`MUTEX_TASKS`] tasks of
    /// a runtime, each of which holds it while it yields to the others, so that they wait for it.
    pub fn bench_mutex_tasks(group: &mut BenchmarkGroup<'_, WallTime>) {
        let runtime = LocalRuntime::new().unwrap();
        let lock = Rc::new(flavour::lock::Mutex::new(()));

        group.throughput(Throughput::Elements((MUTEX_TASKS * MUTEX_ROUNDS) as u64));
        group.bench_function("mutex/4-tasks", |b| {
            b.iter(|| {
                runtime.block_on(async {
                    let takers: Vec<_> = (0..MUTEX_TASKS)
                        .map(|_| {
                            let lock = lock.clone();
                            runtime.spawn("taker", async move {
                                for _ in 0..MUTEX_ROUNDS {
                                    let _guard = lock.lock().await;
                                    yield_now().await;
                                }
                            })
                        })
                        .collect();

                    for taker in takers {
                        taker.await.unwrap();
                    }
                })
            })
        });
    }

    /// Sends `n` messages, waiting for room whenever the channel is full.
    pub async fn send_n(s: &flavour::mpmc::Sender<u64>, n: u64) {
        for i in 0..n {
            s.send(i).await.unwrap();
        }
    }

    /// Receives `n` messages, waiting whenever the channel is empty.
    pub async fn recv_n(r: &flavour::mpmc::Receiver<u64>, n: u64) {
        for _ in 0..n {
            black_box(r.recv().await.unwrap());
        }
    }
}

/// Times the mutex that threads can share, which is built on an event, taken and released
/// [`MUTEX_ROUNDS`] times by each of [`MUTEX_THREADS`] threads at once, and then by tasks.
fn mutex_bench(c: &mut Criterion) {
    let lock = Arc::new(zruntime::sync::lock::Mutex::new(()));
    let crew = Crew::spawn((0..MUTEX_THREADS).map(|_| {
        let lock = lock.clone();
        Box::new(move || {
            for _ in 0..MUTEX_ROUNDS {
                // The guard is dropped at once: the mutex is taken and released.
                drop(block_on(lock.lock()));
            }
        }) as Round
    }));

    let mut group = c.benchmark_group("event");
    group.sample_size(10);
    group.throughput(Throughput::Elements((MUTEX_THREADS * MUTEX_ROUNDS) as u64));
    group.bench_function("mutex/4-threads", |b| {
        b.iter_custom(|iters| crew.time(iters))
    });
    sync::bench_mutex_tasks(&mut group);
    group.finish();

    crew.join();
}

/// Times the mutex for the tasks of one thread, taken and released by several of them.
fn local_mutex_bench(c: &mut Criterion) {
    let mut group = c.benchmark_group("event-local");
    group.sample_size(10);

    local::bench_mutex_tasks(&mut group);

    group.finish();
}

/// How many messages each of `receivers` receives in a round of `senders` senders, which is the
/// same for each, so that they receive exactly the messages that are sent and no receiver is left
/// waiting for one that never comes.
fn receiver_share(senders: usize, receivers: usize) -> u64 {
    let total = senders as u64 * MESSAGES;
    let share = total / receivers as u64;
    assert_eq!(
        share * receivers as u64,
        total,
        "the receivers must share the messages equally"
    );

    share
}

/// Puts the task at the back of its runtime's queue once.
async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();

        Poll::Pending
    })
    .await
}

/// How many messages each sender sends in a round.
const MESSAGES: u64 = 10_000;
/// How many threads contend for the lock in `mutex/4-threads`.
const MUTEX_THREADS: usize = 4;
/// How many tasks contend for the lock in `mutex/4-tasks`.
const MUTEX_TASKS: usize = 4;
/// How many lock/unlock rounds each thread or task runs per timed sample of the `mutex/*` ids.
const MUTEX_ROUNDS: usize = 1000;

criterion_group!(
    benches,
    channel_benches,
    mutex_bench,
    local_channel_benches,
    local_mutex_bench
);
criterion_main!(benches);
