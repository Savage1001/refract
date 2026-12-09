use gpui::{Context, WeakEntity};
use std::{
    collections::HashMap,
    future::poll_fn,
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};

type Work = Box<dyn FnOnce() -> io::Result<()> + Send>;
type ErrorReporter<V> = Arc<dyn Fn(&mut V, &mut Context<V>, String) + Send + Sync>;

struct Job {
    work: Work,
    error_prefix: &'static str,
}

#[derive(Default)]
struct LaneState {
    /// Latest queued job that has not started yet. A newer write replaces
    /// any queued job for the same path: intermediate values are
    /// superseded, so only the newest one ever reaches disk.
    pending: Option<Job>,
    running: bool,
}

/// Serialized background persistence, keyed by target path.
///
/// Preference and layout writes used to run synchronously (including
/// `fsync`) on the GPUI UI thread. This writer keeps one lane per target
/// file: jobs for a path run one at a time, in queue order, on the
/// background executor, and a job queued while another is running
/// replaces the not-yet-started job (latest-write-wins). Callers update
/// in-memory UI state immediately; a failed write is reported back on
/// the UI thread through the reporter closure, unless a newer queued
/// write for the same path supersedes it.
#[derive(Clone, Default)]
pub(crate) struct AsyncPersistence {
    lanes: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<LaneState>>>>>,
    /// Futures waiting in `drain`, woken when a lane goes idle.
    drain_waiters: Arc<Mutex<Vec<Waker>>>,
}

impl AsyncPersistence {
    /// Whether a write for `path` is running or queued. Reload-from-disk
    /// paths must consult this: a queued write is newer than the file on
    /// disk, so reloading would regress the in-memory state it replaces.
    pub(crate) fn is_pending(&self, path: &std::path::Path) -> bool {
        let lane = self
            .lanes
            .lock()
            .expect("persistence lanes")
            .get(path)
            .cloned();
        lane.is_some_and(|lane| {
            let state = lane.lock().expect("persistence lane");
            state.running || state.pending.is_some()
        })
    }

    /// Whether no lane has a running or queued write.
    pub(crate) fn is_idle(&self) -> bool {
        let lanes: Vec<_> = self
            .lanes
            .lock()
            .expect("persistence lanes")
            .values()
            .cloned()
            .collect();
        lanes.iter().all(|lane| {
            let state = lane.lock().expect("persistence lane");
            !state.running && state.pending.is_none()
        })
    }

    /// Wait until every lane is idle. Exit paths (window close, update
    /// restart) await this before teardown so the last writes — window
    /// state just enqueued, plus any recent folder edit — reach disk
    /// instead of dying with the window.
    pub(crate) async fn drain(&self) {
        poll_fn(|cx| {
            // Register first, then check: a lane going idle between the
            // check and registration would otherwise wake nobody.
            self.drain_waiters
                .lock()
                .expect("persistence drain waiters")
                .push(cx.waker().clone());
            if self.is_idle() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    pub(crate) fn enqueue<V: 'static>(
        &self,
        cx: &mut Context<V>,
        path: PathBuf,
        error_prefix: &'static str,
        work: impl FnOnce() -> io::Result<()> + Send + 'static,
        report_error: impl Fn(&mut V, &mut Context<V>, String) + Send + Sync + 'static,
    ) {
        let lane = {
            let mut lanes = self.lanes.lock().expect("persistence lanes");
            lanes
                .entry(path)
                .or_insert_with(|| Arc::new(Mutex::new(LaneState::default())))
                .clone()
        };
        let start_worker = {
            let mut state = lane.lock().expect("persistence lane");
            state.pending = Some(Job {
                work: Box::new(work),
                error_prefix,
            });
            if state.running {
                false
            } else {
                state.running = true;
                true
            }
        };
        if !start_worker {
            return;
        }
        let executor = cx.background_executor().clone();
        let reporter: ErrorReporter<V> = Arc::new(report_error);
        let waiters = self.drain_waiters.clone();
        cx.spawn(async move |view: WeakEntity<V>, cx| {
            run_lane(view, cx, lane, executor, reporter, waiters).await;
        })
        .detach();
    }
}

async fn run_lane<V: 'static>(
    view: WeakEntity<V>,
    cx: &mut gpui::AsyncApp,
    lane: Arc<Mutex<LaneState>>,
    executor: gpui::BackgroundExecutor,
    reporter: ErrorReporter<V>,
    drain_waiters: Arc<Mutex<Vec<Waker>>>,
) {
    loop {
        let job = {
            let mut state = lane.lock().expect("persistence lane");
            match state.pending.take() {
                Some(job) => job,
                None => {
                    state.running = false;
                    drop(state);
                    // This lane just went idle; wake any `drain` waiter.
                    let waiters = std::mem::take(
                        &mut *drain_waiters.lock().expect("persistence drain waiters"),
                    );
                    for waker in waiters {
                        waker.wake();
                    }
                    return;
                }
            }
        };
        let Job { work, error_prefix } = job;
        let result = executor.spawn(async move { work() }).await;
        if let Err(error) = result {
            // A newer write is already queued for this path; its outcome
            // supersedes this failure, so only report a failure that is
            // still the latest word on the file.
            let superseded = lane.lock().expect("persistence lane").pending.is_some();
            if !superseded {
                let message = format!("{error_prefix} {error}");
                let _ = view.update(cx, |view, cx| reporter(view, cx, message));
            }
        }
    }
}
