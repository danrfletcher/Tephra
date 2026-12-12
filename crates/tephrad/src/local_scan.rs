//! The background local scan worker pool (PR-2, G1, G6): what makes
//! `source.register` of a local folder return at once while the folder
//! is walked and indexed.
//!
//! - [`ScanJob`]: one source's initial scan. It carries the source's
//!   per-source cancellation token and the live atomic `index_done` /
//!   `index_total` counters `source.list` merges into its rows.
//! - [`ScanPool`]: at most [`MAX_LOCAL_SCANS`] worker threads run jobs
//!   at the same time; a job submitted while both are busy waits in a
//!   FIFO queue and holds nothing (no thread, no SQLite transaction)
//!   until a worker is free. Workers are started on demand and stop
//!   when the pool is shut down.
//!
//! The pool knows nothing about the registry: the work a job does is a
//! runner closure the registry hands in
//! (`SourceRegistry::run_scan_job`), so this file stays free of the
//! cache, the watcher and the event channel.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;

use crate::ignore::IgnoreRules;
use crate::scan::ScanStats;

/// How many local scans run at the same time. The rest of the jobs wait
/// in the queue (G1: a bounded 1-2 worker pool, so registering many
/// large folders back to back cannot saturate the disk or the CPU).
pub const MAX_LOCAL_SCANS: usize = 2;

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    /// The scan finished cleanly and the source's watcher was started.
    Done(ScanStats),
    /// The scan hit an error it cannot recover from (the root went away,
    /// the OS refused it): the source stays registered and was marked
    /// `offline` or `permission_denied`. The message says why.
    Failed(String),
    /// The job was cancelled (a rescan restart, an unregister, a
    /// shutdown) before it finished: nothing was started for it.
    Cancelled,
}

enum JobState {
    Queued,
    Running,
    Finished(JobOutcome),
}

/// One source's background initial scan.
pub struct ScanJob {
    pub name: String,
    pub source_id: i64,
    pub root: PathBuf,
    /// The rules the scan walks with, shared with the watcher that is
    /// started once the scan has finished.
    pub ignore_rules: Arc<RwLock<IgnoreRules>>,
    /// The per-source cancellation token: set by `source.rescan`,
    /// `source.unregister` and shutdown, checked by the walk before
    /// every file.
    pub cancel: AtomicBool,
    /// `true` for a scan resumed after a restart: the source already holds
    /// rows from the run that was cut short, and the walk reuses the ones
    /// whose file has not changed and prunes the rest (G4).
    pub incremental: bool,
    /// Files processed so far.
    pub done: AtomicUsize,
    /// Files the scan expects to process (the pre-count, raised by the
    /// walk if the tree grew). `done <= total` at every read that loads
    /// `done` first.
    pub total: AtomicUsize,
    state: Mutex<JobState>,
    changed: Condvar,
}

impl ScanJob {
    pub fn new(
        name: &str,
        source_id: i64,
        root: PathBuf,
        ignore_rules: Arc<RwLock<IgnoreRules>>,
    ) -> Arc<Self> {
        Self::with_mode(name, source_id, root, ignore_rules, false)
    }

    /// A job that resumes an interrupted scan: see [`ScanJob::incremental`].
    pub fn resuming(
        name: &str,
        source_id: i64,
        root: PathBuf,
        ignore_rules: Arc<RwLock<IgnoreRules>>,
    ) -> Arc<Self> {
        Self::with_mode(name, source_id, root, ignore_rules, true)
    }

    fn with_mode(
        name: &str,
        source_id: i64,
        root: PathBuf,
        ignore_rules: Arc<RwLock<IgnoreRules>>,
        incremental: bool,
    ) -> Arc<Self> {
        Arc::new(ScanJob {
            name: name.to_string(),
            source_id,
            root,
            ignore_rules,
            cancel: AtomicBool::new(false),
            incremental,
            done: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            state: Mutex::new(JobState::Queued),
            changed: Condvar::new(),
        })
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// `(index_done, index_total)` as `source.list` reports them. `done`
    /// is loaded before `total`, and the walk raises `total` before it
    /// raises `done`, so the pair never reads `done > total`.
    pub fn progress(&self) -> (usize, usize) {
        let done = self.done.load(Ordering::SeqCst);
        let total = self.total.load(Ordering::SeqCst);
        (done, total.max(done))
    }

    fn finish(&self, outcome: JobOutcome) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !matches!(*state, JobState::Finished(_)) {
            *state = JobState::Finished(outcome);
        }
        self.changed.notify_all();
    }

    fn start(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(*state, JobState::Queued) {
            *state = JobState::Running;
        }
    }

    /// Blocks until the job has finished (a worker returned from it, or
    /// it left the queue cancelled) and returns how it ended.
    pub fn wait(&self) -> JobOutcome {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let JobState::Finished(outcome) = &*state {
                return outcome.clone();
            }
            state = self.changed.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Whether the job has finished.
    pub fn is_finished(&self) -> bool {
        matches!(
            *self.state.lock().unwrap_or_else(|p| p.into_inner()),
            JobState::Finished(_)
        )
    }
}

/// What a worker runs for a job.
pub type Runner = Arc<dyn Fn(&Arc<ScanJob>) -> JobOutcome + Send + Sync>;

struct Queue {
    jobs: VecDeque<Arc<ScanJob>>,
    shutdown: bool,
    /// Workers started (never more than [`MAX_LOCAL_SCANS`]).
    workers: usize,
    /// Workers waiting for a job.
    idle: usize,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
}

/// The bounded pool of local scan workers.
pub struct ScanPool {
    shared: Arc<Shared>,
    runner: Runner,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl ScanPool {
    pub fn new(runner: Runner) -> Self {
        ScanPool {
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue {
                    jobs: VecDeque::new(),
                    shutdown: false,
                    workers: 0,
                    idle: 0,
                }),
                wake: Condvar::new(),
            }),
            runner,
            threads: Mutex::new(Vec::new()),
        }
    }

    /// Queues `job`. Returns at once; a worker takes the job when one is
    /// free. A pool that was shut down finishes it cancelled.
    pub fn submit(&self, job: Arc<ScanJob>) {
        let mut queue = self.shared.queue.lock().unwrap_or_else(|p| p.into_inner());
        if queue.shutdown {
            drop(queue);
            job.finish(JobOutcome::Cancelled);
            return;
        }
        queue.jobs.push_back(job);
        let spawn = queue.workers < MAX_LOCAL_SCANS && queue.idle < queue.jobs.len();
        if spawn {
            queue.workers += 1;
        }
        drop(queue);
        if spawn {
            let shared = Arc::clone(&self.shared);
            let runner = Arc::clone(&self.runner);
            match std::thread::Builder::new()
                .name("tephra-local-scan".to_string())
                .spawn(move || worker_loop(shared, runner))
            {
                Ok(handle) => self
                    .threads
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(handle),
                Err(e) => {
                    // No thread: the job stays queued for the workers
                    // that exist. With none at all it would wait
                    // forever, so it is failed instead.
                    let mut queue = self.shared.queue.lock().unwrap_or_else(|p| p.into_inner());
                    queue.workers -= 1;
                    if queue.workers == 0 {
                        let stuck: Vec<_> = queue.jobs.drain(..).collect();
                        drop(queue);
                        for job in stuck {
                            job.finish(JobOutcome::Failed(format!(
                                "could not start a scan worker: {e}"
                            )));
                        }
                    }
                    return;
                }
            }
        }
        self.shared.wake.notify_one();
    }

    /// Cancels `job` and waits until it has stopped. A job still in the
    /// queue is taken out of it (nothing ever ran for it); a running one
    /// stops at its next file, its open chunk rolled back.
    pub fn cancel_and_wait(&self, job: &Arc<ScanJob>) -> JobOutcome {
        job.cancel.store(true, Ordering::SeqCst);
        {
            let mut queue = self.shared.queue.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(at) = queue.jobs.iter().position(|j| Arc::ptr_eq(j, job)) {
                queue.jobs.remove(at);
                drop(queue);
                job.finish(JobOutcome::Cancelled);
            }
        }
        job.wait()
    }

    /// How many jobs wait for a worker.
    pub fn queued(&self) -> usize {
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .jobs
            .len()
    }

    /// Stops the pool: queued jobs finish cancelled, running ones stop
    /// at their next file (the caller sets their tokens first), and the
    /// workers are joined.
    pub fn shutdown(&self) {
        let queued: Vec<_> = {
            let mut queue = self.shared.queue.lock().unwrap_or_else(|p| p.into_inner());
            queue.shutdown = true;
            queue.jobs.drain(..).collect()
        };
        for job in queued {
            job.cancel.store(true, Ordering::SeqCst);
            job.finish(JobOutcome::Cancelled);
        }
        self.shared.wake.notify_all();
        let threads: Vec<_> = self
            .threads
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        for thread in threads {
            let _ = thread.join();
        }
    }
}

fn worker_loop(shared: Arc<Shared>, runner: Runner) {
    loop {
        let job = {
            let mut queue = shared.queue.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if queue.shutdown {
                    return;
                }
                if let Some(job) = queue.jobs.pop_front() {
                    break job;
                }
                queue.idle += 1;
                queue = shared.wake.wait(queue).unwrap_or_else(|p| p.into_inner());
                queue.idle -= 1;
            }
        };
        job.start();
        let outcome = if job.cancelled() {
            JobOutcome::Cancelled
        } else {
            // A panic in one scan must not take the worker (and so a
            // slot of the pool) down with it.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runner(&job)))
                .unwrap_or_else(|_| JobOutcome::Failed("the scan worker panicked".to_string()))
        };
        job.finish(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    fn job(name: &str) -> Arc<ScanJob> {
        ScanJob::new(
            name,
            1,
            PathBuf::from("/nowhere"),
            Arc::new(RwLock::new(IgnoreRules::default())),
        )
    }

    #[test]
    fn at_most_the_cap_run_at_once_and_the_rest_wait_in_order() {
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let order = Arc::new(Mutex::new(Vec::new()));
        let runner: Runner = {
            let (running, peak, release_rx, order) = (
                Arc::clone(&running),
                Arc::clone(&peak),
                Arc::clone(&release_rx),
                Arc::clone(&order),
            );
            Arc::new(move |job: &Arc<ScanJob>| {
                order.lock().unwrap().push(job.name.clone());
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
                running.fetch_sub(1, Ordering::SeqCst);
                JobOutcome::Done(ScanStats::default())
            })
        };
        let pool = ScanPool::new(runner);
        let jobs: Vec<_> = ["a", "b", "c", "d"].iter().map(|n| job(n)).collect();
        for j in &jobs {
            pool.submit(Arc::clone(j));
        }
        // Two run, two wait.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while running.load(Ordering::SeqCst) < MAX_LOCAL_SCANS {
            assert!(
                std::time::Instant::now() < deadline,
                "workers did not start"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(running.load(Ordering::SeqCst), MAX_LOCAL_SCANS);
        assert_eq!(pool.queued(), 2);
        for _ in 0..4 {
            release_tx.send(()).unwrap();
        }
        for j in &jobs {
            assert_eq!(j.wait(), JobOutcome::Done(ScanStats::default()));
        }
        assert_eq!(peak.load(Ordering::SeqCst), MAX_LOCAL_SCANS);
        assert_eq!(order.lock().unwrap().len(), 4);
        pool.shutdown();
    }

    #[test]
    fn a_queued_job_cancelled_never_runs_and_a_running_one_is_waited_for() {
        let (started_tx, started_rx) = mpsc::channel::<String>();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let runner: Runner = {
            let ran = Arc::clone(&ran);
            Arc::new(move |job: &Arc<ScanJob>| {
                ran.lock().unwrap().push(job.name.clone());
                let _ = started_tx.send(job.name.clone());
                while !job.cancelled() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                JobOutcome::Cancelled
            })
        };
        let pool = ScanPool::new(runner);
        let (a, b, c) = (job("a"), job("b"), job("c"));
        for j in [&a, &b, &c] {
            pool.submit(Arc::clone(j));
        }
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // `c` is still queued: cancelling it takes it out, unrun.
        assert_eq!(pool.cancel_and_wait(&c), JobOutcome::Cancelled);
        assert!(!ran.lock().unwrap().contains(&"c".to_string()));
        // Cancelling the running ones frees the slots.
        assert_eq!(pool.cancel_and_wait(&a), JobOutcome::Cancelled);
        assert_eq!(pool.cancel_and_wait(&b), JobOutcome::Cancelled);
        pool.shutdown();
        // A submit after shutdown finishes cancelled, at once.
        let late = job("late");
        pool.submit(Arc::clone(&late));
        assert_eq!(late.wait(), JobOutcome::Cancelled);
    }

    #[test]
    fn progress_never_reads_done_above_total() {
        let j = job("p");
        j.done.store(7, Ordering::SeqCst);
        j.total.store(3, Ordering::SeqCst);
        assert_eq!(j.progress(), (7, 7));
        j.total.store(10, Ordering::SeqCst);
        assert_eq!(j.progress(), (7, 10));
    }

    #[test]
    fn a_panicking_job_fails_without_losing_the_worker() {
        let runner: Runner = Arc::new(|job: &Arc<ScanJob>| {
            if job.name == "boom" {
                panic!("boom");
            }
            JobOutcome::Done(ScanStats::default())
        });
        let pool = ScanPool::new(runner);
        let (boom, fine) = (job("boom"), job("fine"));
        pool.submit(Arc::clone(&boom));
        assert!(matches!(boom.wait(), JobOutcome::Failed(_)));
        pool.submit(Arc::clone(&fine));
        assert_eq!(fine.wait(), JobOutcome::Done(ScanStats::default()));
        pool.shutdown();
    }
}
