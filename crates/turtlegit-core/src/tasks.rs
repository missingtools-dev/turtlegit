//! Background task runner used by every long-running operation (file copy,
//! git commands, ...). UI-toolkit agnostic: results are delivered through
//! callbacks that run on a worker thread; the UI layer forwards them to its
//! own event loop (e.g. `slint::invoke_from_event_loop`).
//!
//! CONTRACT (frozen): the public items below are used by
//! `turtlegit-ui` and later by the git/file-operation code.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

/// Identifies a spawned task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskId(pub u64);

/// Progress report from a running task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    /// `None` when the total is unknown.
    pub total: Option<u64>,
    pub message: String,
}

/// How a task ended.
#[derive(Debug)]
pub enum TaskOutcome<T> {
    Done(T),
    /// The job observed the cancel flag and returned early, or was cancelled
    /// before it started running.
    Cancelled,
    /// The job panicked; the payload message (if it was a string).
    Panicked(String),
}

/// Handed to every job so it can poll for cancellation and report progress.
pub struct TaskContext {
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) progress: Option<Arc<dyn Fn(Progress) + Send + Sync>>,
}

impl TaskContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// No-op when the task was spawned without a progress callback.
    pub fn report(&self, p: Progress) {
        if let Some(f) = &self.progress {
            f(p);
        }
    }
}

/// Lets the caller cancel a task. Cancellation is cooperative.
#[derive(Debug, Clone)]
pub struct TaskHandle {
    pub id: TaskId,
    pub(crate) cancel: Arc<AtomicBool>,
}

impl TaskHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Queue {
    jobs: VecDeque<Job>,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
}

impl Shared {
    /// Jobs never run while the lock is held, so poisoning cannot leave the
    /// queue inconsistent; recover from it instead of propagating.
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn worker_loop(shared: &Shared) {
    loop {
        let job = {
            let mut q = shared.lock();
            loop {
                if let Some(j) = q.jobs.pop_front() {
                    break j;
                }
                if q.closed {
                    return;
                }
                q = shared.ready.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        job();
    }
}

fn panic_message(p: Box<dyn Any + Send>) -> String {
    match p.downcast::<String>() {
        Ok(s) => *s,
        Err(p) => match p.downcast::<&'static str>() {
            Ok(s) => (*s).to_string(),
            Err(_) => "task panicked with a non-string payload".to_string(),
        },
    }
}

/// Fixed-size worker pool. Dropping the runner stops accepting work and lets
/// running jobs finish (it must not hang the process on exit).
///
/// On drop, jobs that are still queued are run to completion (their
/// `on_done` is called, so callers are never left waiting); the drop blocks
/// until every worker has exited.
pub struct TaskRunner {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    next_id: AtomicU64,
}

impl TaskRunner {
    /// `workers` is clamped to at least 1.
    pub fn new(workers: usize) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
        });
        let workers = (0..workers.max(1))
            .map(|i| {
                let shared = Arc::clone(&shared);
                thread::Builder::new()
                    .name(format!("turtlegit-task-{i}"))
                    .spawn(move || worker_loop(&shared))
                    .expect("failed to spawn task worker thread")
            })
            .collect();
        Self {
            shared,
            workers,
            next_id: AtomicU64::new(1),
        }
    }

    /// Run `job` on a worker thread, then call `on_done` (on that same thread)
    /// with the outcome. Tasks are started in submission order.
    ///
    /// Outcome rule: if the cancel flag is set before the job starts, the job
    /// is skipped and `on_done` gets `Cancelled`. If the flag is set when the
    /// job returns, the outcome is `Cancelled` and the job's value is
    /// discarded. A panicking job yields `Panicked`. `on_done` runs exactly
    /// once; a panic inside it is caught and logged.
    pub fn spawn<T, F, D>(&self, name: &str, job: F, on_done: D) -> TaskHandle
    where
        T: Send + 'static,
        F: FnOnce(&TaskContext) -> T + Send + 'static,
        D: FnOnce(TaskOutcome<T>) + Send + 'static,
    {
        self.submit(name, job, None, on_done)
    }

    /// Like [`spawn`](Self::spawn) with a progress callback (called on the worker thread).
    pub fn spawn_with_progress<T, F, P, D>(
        &self,
        name: &str,
        job: F,
        on_progress: P,
        on_done: D,
    ) -> TaskHandle
    where
        T: Send + 'static,
        F: FnOnce(&TaskContext) -> T + Send + 'static,
        P: Fn(Progress) + Send + Sync + 'static,
        D: FnOnce(TaskOutcome<T>) + Send + 'static,
    {
        self.submit(name, job, Some(Arc::new(on_progress)), on_done)
    }

    fn submit<T, F, D>(
        &self,
        name: &str,
        job: F,
        progress: Option<Arc<dyn Fn(Progress) + Send + Sync>>,
        on_done: D,
    ) -> TaskHandle
    where
        T: Send + 'static,
        F: FnOnce(&TaskContext) -> T + Send + 'static,
        D: FnOnce(TaskOutcome<T>) + Send + 'static,
    {
        let id = TaskId(self.next_id.fetch_add(1, Ordering::Relaxed));
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = TaskHandle {
            id,
            cancel: Arc::clone(&cancel),
        };
        let name = name.to_string();

        let run: Job = Box::new(move || {
            let outcome = if cancel.load(Ordering::Relaxed) {
                tracing::debug!(task = %name, id = id.0, "task cancelled before start");
                TaskOutcome::Cancelled
            } else {
                tracing::debug!(task = %name, id = id.0, "task started");
                let ctx = TaskContext {
                    cancel: Arc::clone(&cancel),
                    progress,
                };
                match catch_unwind(AssertUnwindSafe(|| job(&ctx))) {
                    Ok(_) if cancel.load(Ordering::Relaxed) => TaskOutcome::Cancelled,
                    Ok(v) => TaskOutcome::Done(v),
                    Err(p) => {
                        let msg = panic_message(p);
                        tracing::error!(task = %name, id = id.0, panic = %msg, "task panicked");
                        TaskOutcome::Panicked(msg)
                    }
                }
            };
            let label = match &outcome {
                TaskOutcome::Done(_) => "done",
                TaskOutcome::Cancelled => "cancelled",
                TaskOutcome::Panicked(_) => "panicked",
            };
            tracing::debug!(task = %name, id = id.0, outcome = label, "task finished");
            if let Err(p) = catch_unwind(AssertUnwindSafe(|| on_done(outcome))) {
                tracing::error!(
                    task = %name,
                    id = id.0,
                    panic = %panic_message(p),
                    "on_done callback panicked"
                );
            }
        });

        self.shared.lock().jobs.push_back(run);
        self.shared.ready.notify_one();
        handle
    }
}

impl Drop for TaskRunner {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.ready.notify_all();
        let me = thread::current().id();
        for w in self.workers.drain(..) {
            // Dropped from inside a worker (e.g. captured by on_done): cannot join ourselves.
            if w.thread().id() != me {
                let _ = w.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::mpsc;
    use std::sync::Barrier;
    use std::time::Duration;

    const T: Duration = Duration::from_secs(10);

    #[test]
    fn runs_in_submission_order_with_one_worker() {
        let r = TaskRunner::new(1);
        let (tx, rx) = mpsc::channel();
        for i in 0..50 {
            let tx = tx.clone();
            r.spawn(
                "ord",
                move |_| i,
                move |o| {
                    if let TaskOutcome::Done(v) = o {
                        tx.send(v).unwrap();
                    }
                },
            );
        }
        let got: Vec<i32> = (0..50).map(|_| rx.recv_timeout(T).unwrap()).collect();
        assert_eq!(got, (0..50).collect::<Vec<_>>());
    }

    #[test]
    fn zero_workers_is_clamped() {
        let r = TaskRunner::new(0);
        let (tx, rx) = mpsc::channel();
        r.spawn(
            "z",
            |_| 7,
            move |o| tx.send(matches!(o, TaskOutcome::Done(7))).unwrap(),
        );
        assert!(rx.recv_timeout(T).unwrap());
    }

    #[test]
    fn runs_in_parallel_with_n_workers() {
        let n = 4;
        let r = TaskRunner::new(n);
        let barrier = Arc::new(Barrier::new(n));
        let (tx, rx) = mpsc::channel();
        for _ in 0..n {
            let b = Arc::clone(&barrier);
            let tx = tx.clone();
            // Only completes if all n jobs run at the same time.
            r.spawn(
                "par",
                move |_| {
                    b.wait();
                },
                move |o| {
                    tx.send(matches!(o, TaskOutcome::Done(_))).unwrap();
                },
            );
        }
        for _ in 0..n {
            assert!(rx.recv_timeout(T).unwrap());
        }
    }

    #[test]
    fn progress_is_delivered() {
        let r = TaskRunner::new(1);
        let (ptx, prx) = mpsc::channel();
        let (dtx, drx) = mpsc::channel();
        r.spawn_with_progress(
            "prog",
            |ctx| {
                for i in 1..=3 {
                    ctx.report(Progress {
                        done: i,
                        total: Some(3),
                        message: format!("step {i}"),
                    });
                }
            },
            move |p| ptx.send(p).unwrap(),
            move |o| dtx.send(matches!(o, TaskOutcome::Done(()))).unwrap(),
        );
        assert!(drx.recv_timeout(T).unwrap());
        let got: Vec<Progress> = prx.try_iter().collect();
        assert_eq!(got.len(), 3);
        assert_eq!(got[2].done, 3);
        assert_eq!(got[2].total, Some(3));
        assert_eq!(got[0].message, "step 1");
    }

    #[test]
    fn report_without_callback_is_noop() {
        let r = TaskRunner::new(1);
        let (tx, rx) = mpsc::channel();
        r.spawn(
            "np",
            |ctx| {
                ctx.report(Progress {
                    done: 1,
                    total: None,
                    message: String::new(),
                })
            },
            move |o| tx.send(matches!(o, TaskOutcome::Done(()))).unwrap(),
        );
        assert!(rx.recv_timeout(T).unwrap());
    }

    #[test]
    fn cancel_before_start_skips_job() {
        let r = TaskRunner::new(1);
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel();
        // Occupy the only worker.
        r.spawn(
            "blocker",
            move |_| {
                started_tx.send(()).unwrap();
                gate_rx.recv_timeout(T).unwrap();
            },
            |_| {},
        );
        started_rx.recv_timeout(T).unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let ran2 = Arc::clone(&ran);
        let (tx, rx) = mpsc::channel();
        let h = r.spawn(
            "victim",
            move |_| ran2.store(true, Ordering::SeqCst),
            move |o| tx.send(matches!(o, TaskOutcome::Cancelled)).unwrap(),
        );
        h.cancel();
        gate_tx.send(()).unwrap();
        assert!(rx.recv_timeout(T).unwrap());
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[test]
    fn cooperative_cancel_mid_job() {
        let r = TaskRunner::new(1);
        let (started_tx, started_rx) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let h = r.spawn(
            "coop",
            move |ctx| {
                started_tx.send(()).unwrap();
                while !ctx.is_cancelled() {
                    thread::yield_now();
                }
                42
            },
            move |o| tx.send(matches!(o, TaskOutcome::Cancelled)).unwrap(),
        );
        started_rx.recv_timeout(T).unwrap();
        h.cancel();
        assert!(rx.recv_timeout(T).unwrap());
    }

    #[test]
    fn panic_is_isolated_and_worker_survives() {
        let r = TaskRunner::new(1);
        let (tx, rx) = mpsc::channel();
        let tx2 = tx.clone();
        r.spawn(
            "boom",
            |_| -> i32 { panic!("kaboom") },
            move |o| match o {
                TaskOutcome::Panicked(m) => tx.send(m).unwrap(),
                _ => tx.send("wrong".into()).unwrap(),
            },
        );
        r.spawn(
            "boom-string",
            |_| -> i32 { panic!("{}", String::from("formatted")) },
            move |o| match o {
                TaskOutcome::Panicked(m) => tx2.send(m).unwrap(),
                _ => tx2.send("wrong".into()).unwrap(),
            },
        );
        assert_eq!(rx.recv_timeout(T).unwrap(), "kaboom");
        assert_eq!(rx.recv_timeout(T).unwrap(), "formatted");
        let (tx, rx) = mpsc::channel();
        r.spawn(
            "after",
            |_| 1,
            move |o| tx.send(matches!(o, TaskOutcome::Done(1))).unwrap(),
        );
        assert!(rx.recv_timeout(T).unwrap());
    }

    #[test]
    fn on_done_panic_does_not_kill_worker() {
        let r = TaskRunner::new(1);
        r.spawn("p", |_| (), |_| panic!("in on_done"));
        let (tx, rx) = mpsc::channel();
        r.spawn(
            "after",
            |_| 1,
            move |o| tx.send(matches!(o, TaskOutcome::Done(1))).unwrap(),
        );
        assert!(rx.recv_timeout(T).unwrap());
    }

    #[test]
    fn drop_joins_idle_workers() {
        let r = TaskRunner::new(8);
        drop(r); // must not hang
    }

    #[test]
    fn drop_runs_queued_jobs_to_completion() {
        let count = Arc::new(AtomicU64::new(0));
        {
            let r = TaskRunner::new(2);
            for _ in 0..20 {
                let c = Arc::clone(&count);
                r.spawn(
                    "q",
                    |_| (),
                    move |_| {
                        c.fetch_add(1, Ordering::SeqCst);
                    },
                );
            }
        }
        assert_eq!(count.load(Ordering::SeqCst), 20);
    }

    #[test]
    fn on_done_called_exactly_once() {
        let count = Arc::new(AtomicU64::new(0));
        {
            let r = TaskRunner::new(3);
            for i in 0..30 {
                let c = Arc::clone(&count);
                let h = r.spawn(
                    "once",
                    move |_| {
                        if i % 3 == 0 {
                            panic!("x")
                        }
                    },
                    move |_| {
                        c.fetch_add(1, Ordering::SeqCst);
                    },
                );
                if i % 5 == 0 {
                    h.cancel();
                }
            }
        }
        assert_eq!(count.load(Ordering::SeqCst), 30);
    }

    #[test]
    fn ids_are_unique_and_increasing() {
        let r = TaskRunner::new(2);
        let ids: Vec<u64> = (0..100)
            .map(|_| r.spawn("id", |_| (), |_| {}).id.0)
            .collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 100);
    }
}
