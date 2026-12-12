//! The background purge worker (PR-3, G3, G4): what finishes the removal
//! of a source that `source.unregister` only tombstoned.
//!
//! `source.unregister` takes a local source out of every reader at once
//! ([`tephra_cache::Cache::tombstone_source`]) and returns; its `units` and
//! everything that hangs off them are deleted here, afterwards, in small
//! transactions:
//!
//! - [`purge_tombstone`]: the batch loop for ONE tombstoned source. Every
//!   transaction deletes at most `limit` units
//!   ([`tephra_cache::Cache::delete_source_batch`]), then the worker gives
//!   readers and other writers a turn (a short sleep) before the next, and
//!   the loop ends by deleting the tombstoned `sources` row
//!   ([`tephra_cache::Cache::finalize_tombstoned_source`]). A `SQLITE_BUSY`
//!   is retried by [`crate::registry::retry_cache_on_busy`] and never ends
//!   the loop; it checks its stop flag before every batch.
//! - [`PurgeQueue`]: ONE worker thread, started on demand, that takes
//!   tombstoned source ids from a FIFO queue (an id queued twice is purged
//!   once) and runs the loop on each. Stopping it ([`PurgeQueue::shutdown`])
//!   makes the loop in progress return after its current batch and joins
//!   the thread; what was left stays tombstoned in the cache, and the next
//!   start finds it again (`Cache::list_tombstoned_sources`).
//!
//! The queue knows nothing about the registry: the work for one id is a
//! runner closure the registry hands in, so this file stays free of the
//! watcher, the scan pool and the event channel.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tephra_cache::Cache;

use crate::registry::retry_cache_on_busy;
use crate::writer_gate::WriterGate;

/// Units one purge transaction deletes (the cache's own default, inside
/// the 200-500 row bound of F3).
pub const PURGE_BATCH_SIZE: usize = tephra_cache::DEFAULT_BATCH_SIZE;

/// How long the worker leaves the database alone between two batches, so
/// a reader or another writer is never queued behind a run of deletes.
pub const PURGE_YIELD: Duration = Duration::from_millis(5);

/// How many failed attempts in a row (each already retried on
/// `SQLITE_BUSY`) end a purge. The tombstone stays and the next start
/// resumes it.
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// How many times in a row a source with no units left may fail to
/// finalize before the purge gives up (it should never happen: a finalize
/// refused with no units left means the source stopped being a tombstone,
/// which ends the loop first).
const MAX_EMPTY_ROUNDS: u32 = 3;

/// How a purge of one tombstoned source ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurgeOutcome {
    /// Every row of the source is gone, its `sources` row included (or it
    /// was gone before this run looked). `units` is how many units this
    /// run deleted.
    Done { units: usize },
    /// A shutdown arrived first; the tombstone is left for the next start.
    Stopped,
    /// The cache kept failing; the tombstone is left for the next start.
    GaveUp(String),
}

/// Called after every committed batch with the source id and how many
/// units that batch deleted. A test seam (it can hold the purge between
/// two batches and see every batch's size); the daemon sets none.
pub type PurgeBatchHook = Arc<dyn Fn(i64, usize) + Send + Sync>;

/// The knobs of one purge: how big a batch is and how long the worker
/// pauses after it.
#[derive(Clone, Copy)]
pub struct PurgeLimits {
    pub batch: usize,
    pub pause: Duration,
}

impl Default for PurgeLimits {
    fn default() -> Self {
        PurgeLimits {
            batch: PURGE_BATCH_SIZE,
            pause: PURGE_YIELD,
        }
    }
}

/// Deletes the tombstoned source `source_id` completely, in batches of at
/// most `limits.batch` units, and returns how it ended (see the module
/// doc). Never touches a source that is not a tombstone: the cache
/// refuses, and a live source's id ends the loop at once as `Done` with no
/// unit deleted.
pub fn purge_tombstone(
    cache: &Cache,
    gate: &WriterGate,
    source_id: i64,
    limits: PurgeLimits,
    stop: &AtomicBool,
    on_batch: Option<&PurgeBatchHook>,
) -> PurgeOutcome {
    let mut deleted = 0usize;
    let mut failures = 0u32;
    let mut empty_rounds = 0u32;
    loop {
        if stop.load(Ordering::SeqCst) {
            return PurgeOutcome::Stopped;
        }
        let step = retry_cache_on_busy(gate, || cache.delete_source_batch(source_id, limits.batch));
        let step = match step {
            Ok(n) if n > 0 => {
                deleted += n;
                failures = 0;
                empty_rounds = 0;
                if let Some(hook) = on_batch {
                    hook(source_id, n);
                }
                pause(limits.pause);
                continue;
            }
            // No unit left: finish the removal.
            Ok(_) => retry_cache_on_busy(gate, || cache.finalize_tombstoned_source(source_id)),
            Err(e) => Err(e),
        };
        match step {
            Ok(true) => return PurgeOutcome::Done { units: deleted },
            Ok(false) => {
                // Refused: either a unit appeared again (a write that was
                // in flight when the source was tombstoned), which the
                // next batch deletes, or the source is no longer a
                // tombstone at all (already finalized by an earlier run).
                match retry_cache_on_busy(gate, || cache.list_tombstoned_sources()) {
                    Ok(ids) if !ids.contains(&source_id) => {
                        return PurgeOutcome::Done { units: deleted }
                    }
                    Ok(_) => {
                        empty_rounds += 1;
                        if empty_rounds >= MAX_EMPTY_ROUNDS {
                            return PurgeOutcome::GaveUp(format!(
                                "tombstoned source {source_id} has no units left but cannot be finalized"
                            ));
                        }
                        pause(limits.pause);
                    }
                    Err(e) => {
                        failures += 1;
                        if failures >= MAX_CONSECUTIVE_FAILURES {
                            return PurgeOutcome::GaveUp(e.to_string());
                        }
                        pause(limits.pause);
                    }
                }
            }
            Err(e) => {
                failures += 1;
                tracing::warn!(source_id, error = %e, failures, "a purge step failed; trying again");
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    return PurgeOutcome::GaveUp(e.to_string());
                }
                pause(limits.pause.max(Duration::from_millis(50)));
            }
        }
    }
}

fn pause(d: Duration) {
    if d.is_zero() {
        std::thread::yield_now();
    } else {
        std::thread::sleep(d);
    }
}

/// What the worker runs for one tombstoned source id; it gets the queue's
/// stop flag.
pub type Runner = Arc<dyn Fn(i64, &AtomicBool) -> PurgeOutcome + Send + Sync>;

struct State {
    queue: VecDeque<i64>,
    /// The id being purged right now.
    active: Option<i64>,
    started: bool,
}

struct Shared {
    state: Mutex<State>,
    /// The worker waits here for an id.
    wake: Condvar,
    /// `wait_idle` waits here for the queue to empty.
    idle: Condvar,
    stop: AtomicBool,
}

/// The single background purge worker and its queue.
pub struct PurgeQueue {
    shared: Arc<Shared>,
    runner: Runner,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PurgeQueue {
    pub fn new(runner: Runner) -> Self {
        PurgeQueue {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    queue: VecDeque::new(),
                    active: None,
                    started: false,
                }),
                wake: Condvar::new(),
                idle: Condvar::new(),
                stop: AtomicBool::new(false),
            }),
            runner,
            thread: Mutex::new(None),
        }
    }

    /// Queues the purge of `source_id` and returns at once. `false` when
    /// the queue was shut down (nothing is queued; the tombstone is
    /// resumed by the next start). An id that is already queued or being
    /// purged is not queued twice.
    pub fn enqueue(&self, source_id: i64) -> bool {
        if self.shared.stop.load(Ordering::SeqCst) {
            return false;
        }
        let spawn = {
            let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.active == Some(source_id) || state.queue.contains(&source_id) {
                return true;
            }
            state.queue.push_back(source_id);
            let spawn = !state.started;
            state.started = true;
            spawn
        };
        if spawn {
            let shared = Arc::clone(&self.shared);
            let runner = Arc::clone(&self.runner);
            match std::thread::Builder::new()
                .name("tephra-purge".to_string())
                .spawn(move || worker_loop(shared, runner))
            {
                Ok(handle) => {
                    *self.thread.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
                }
                Err(e) => {
                    // No thread: nothing will ever take the queue, so the
                    // ids stay tombstoned for the next start.
                    tracing::warn!(error = %e, "could not start the purge worker; tombstones stay for the next start");
                    let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.queue.clear();
                    state.started = false;
                    self.shared.idle.notify_all();
                    return false;
                }
            }
        }
        self.shared.wake.notify_one();
        true
    }

    /// How many ids wait or are being purged.
    pub fn pending(&self) -> usize {
        let state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.queue.len() + usize::from(state.active.is_some())
    }

    /// Blocks until nothing is queued or being purged, or `timeout`
    /// passes; `true` when it is idle.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        while !(state.queue.is_empty() && state.active.is_none()) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = self
                .shared
                .idle
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        true
    }

    /// Asks the worker to stop: the purge in progress returns after its
    /// current batch and nothing queued starts. Does not wait; see
    /// [`PurgeQueue::shutdown`].
    pub fn request_stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Under the state lock, so the worker cannot check the flag, see
        // it unset and start waiting after this notification went by.
        let _state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        self.shared.wake.notify_all();
    }

    /// Stops the worker and joins its thread. Safe to call twice.
    pub fn shutdown(&self) {
        self.request_stop();
        let handle = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.queue.clear();
        self.shared.idle.notify_all();
    }
}

fn worker_loop(shared: Arc<Shared>, runner: Runner) {
    loop {
        let id = {
            let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if shared.stop.load(Ordering::SeqCst) {
                    state.active = None;
                    shared.idle.notify_all();
                    return;
                }
                if let Some(id) = state.queue.pop_front() {
                    state.active = Some(id);
                    break id;
                }
                state = shared.wake.wait(state).unwrap_or_else(|p| p.into_inner());
            }
        };
        // A panic in one purge must not take the worker down with it.
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runner(id, &shared.stop)))
                .unwrap_or_else(|_| PurgeOutcome::GaveUp("the purge worker panicked".to_string()));
        match &outcome {
            PurgeOutcome::Done { units } => {
                tracing::info!(source_id = id, units, "purged a removed source");
            }
            PurgeOutcome::Stopped => {
                tracing::info!(
                    source_id = id,
                    "purge stopped; it resumes on the next start"
                );
            }
            PurgeOutcome::GaveUp(why) => {
                tracing::warn!(source_id = id, error = %why, "purge gave up; it resumes on the next start");
            }
        }
        let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
        state.active = None;
        shared.idle.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    #[test]
    fn an_id_is_purged_once_in_order_and_wait_idle_sees_the_end() {
        let ran = Arc::new(Mutex::new(Vec::new()));
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate_rx = Arc::new(Mutex::new(gate_rx));
        let runner: Runner = {
            let ran = Arc::clone(&ran);
            let gate_rx = Arc::clone(&gate_rx);
            Arc::new(move |id, _stop| {
                ran.lock().unwrap().push(id);
                let _ = gate_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                PurgeOutcome::Done { units: 0 }
            })
        };
        let queue = PurgeQueue::new(runner);
        assert!(queue.enqueue(1));
        assert!(queue.enqueue(2));
        // Queued twice while 1 runs and 2 waits: not queued again.
        assert!(queue.enqueue(1));
        assert!(queue.enqueue(2));
        assert!(!queue.wait_idle(Duration::from_millis(50)));
        for _ in 0..4 {
            let _ = gate_tx.send(());
        }
        assert!(queue.wait_idle(Duration::from_secs(5)));
        assert_eq!(*ran.lock().unwrap(), vec![1, 2]);
        assert_eq!(queue.pending(), 0);
        queue.shutdown();
        // A queue that was shut down takes nothing and its second shutdown
        // is harmless.
        assert!(!queue.enqueue(3));
        queue.shutdown();
    }

    #[test]
    fn shutdown_stops_a_running_purge_and_drops_what_waits() {
        let started = Arc::new(AtomicUsize::new(0));
        let runner: Runner = {
            let started = Arc::clone(&started);
            Arc::new(move |_id, stop| {
                started.fetch_add(1, Ordering::SeqCst);
                while !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                PurgeOutcome::Stopped
            })
        };
        let queue = PurgeQueue::new(runner);
        queue.enqueue(1);
        queue.enqueue(2);
        let deadline = Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the worker did not start");
            std::thread::sleep(Duration::from_millis(2));
        }
        let began = Instant::now();
        queue.shutdown();
        assert!(began.elapsed() < Duration::from_secs(2));
        assert_eq!(started.load(Ordering::SeqCst), 1, "2 never started");
        assert_eq!(queue.pending(), 0);
    }

    #[test]
    fn a_panicking_purge_does_not_lose_the_worker() {
        let runner: Runner = Arc::new(|id, _stop| {
            if id == 1 {
                panic!("boom");
            }
            PurgeOutcome::Done { units: 0 }
        });
        let queue = PurgeQueue::new(runner);
        queue.enqueue(1);
        queue.enqueue(2);
        assert!(queue.wait_idle(Duration::from_secs(5)));
        queue.shutdown();
    }
}
