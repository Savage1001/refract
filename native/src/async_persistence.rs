use gpui::{AsyncApp, Context};
use std::{
    collections::HashMap,
    future::poll_fn,
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};

type Work = Box<dyn FnOnce() -> io::Result<()> + Send>;
/// Per-job callbacks, type-erased at enqueue time (each captures the
/// enqueueing entity's weak handle). Storing them on the job — rather
/// than on whoever spawned the lane worker — keeps every coalesced
/// write's own reporter: a replacement queued behind a running write
/// must report with its own context, not the running job's.
type SuccessCallback = Box<dyn FnOnce(&mut AsyncApp) + Send>;
/// Reports a failed write to the enqueueing view. Returns whether the
/// view still existed to receive it: a tab can close while its write
/// is in flight, and a critical failure must not vanish with it.
type ErrorCallback = Box<dyn FnOnce(&mut AsyncApp, String) -> bool + Send>;

struct Job {
    work: Work,
    error_prefix: &'static str,
    critical: bool,
    on_success: Option<SuccessCallback>,
    on_error: ErrorCallback,
}

#[derive(Default)]
struct LaneState {
    /// Latest queued job that has not started yet. A newer write replaces
    /// any queued job for the same path: intermediate values are
    /// superseded, so only the newest one ever reaches disk.
    pending: Option<Job>,
    running: bool,
}

/// Critical failures across every Library sharing one writer, keyed by
/// a serial that bumps on every failure. Best-effort writes (whose
/// error callbacks only log) never enter this state, so they can never
/// block exit. Exit draining snapshots `serial` and compares it after
/// `drain`, catching failures noted by sibling tab Libraries as well
/// as its own; `pending` carries the messages to toast once on the
/// visible Library.
#[derive(Default)]
struct CriticalErrors {
    serial: u64,
    pending: Vec<String>,
}

impl CriticalErrors {
    fn note(&mut self, message: String) {
        self.serial = self.serial.wrapping_add(1);
        self.pending.push(message);
    }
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
    critical_errors: Arc<Mutex<CriticalErrors>>,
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

    /// Record a critical failure (one a Library surfaces as a toast via
    /// `note_persistence_error`). Every clone of this writer shares the
    /// queue and serial counter, so any visible Library render or exit
    /// drain sees failures noted by sibling tabs.
    pub(crate) fn note_critical_error(&self, message: String) {
        self.critical_errors
            .lock()
            .expect("persistence critical errors")
            .note(message);
    }

    pub(crate) fn critical_error_serial(&self) -> u64 {
        self.critical_errors
            .lock()
            .expect("persistence critical errors")
            .serial
    }

    pub(crate) fn has_critical_errors(&self) -> bool {
        !self
            .critical_errors
            .lock()
            .expect("persistence critical errors")
            .pending
            .is_empty()
    }

    /// Take every pending critical error in note order, exactly once.
    pub(crate) fn take_critical_errors(&self) -> Vec<String> {
        let mut errors = self
            .critical_errors
            .lock()
            .expect("persistence critical errors");
        if errors.pending.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut errors.pending)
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
            // Check before registering: an already idle writer has
            // nothing to wait for, and pushing first would leave a
            // stale waker in the vec until some later lane finished.
            if self.is_idle() {
                return Poll::Ready(());
            }
            {
                let mut waiters = self
                    .drain_waiters
                    .lock()
                    .expect("persistence drain waiters");
                waiters.push(cx.waker().clone());
                // Re-check under the waiters lock: a lane going idle
                // between the check above and the push already took (and
                // woke) the previous waiters, so this waker would never
                // be woken. Take it back and finish.
                if self.is_idle() {
                    waiters.pop();
                    return Poll::Ready(());
                }
            }
            Poll::Pending
        })
        .await;
    }

    pub(crate) fn enqueue<V: 'static>(
        &self,
        cx: &mut Context<V>,
        path: PathBuf,
        error_prefix: &'static str,
        work: impl FnOnce() -> io::Result<()> + Send + 'static,
        on_success: impl Fn(&mut V, &mut Context<V>) + Send + Sync + 'static,
        report_error: impl Fn(&mut V, &mut Context<V>, String) + Send + Sync + 'static,
    ) {
        let (on_success, on_error) = bind_callbacks(cx, on_success, report_error);
        self.enqueue_job(
            cx,
            path,
            Job {
                work: Box::new(work),
                error_prefix,
                critical: false,
                on_success: Some(on_success),
                on_error,
            },
        );
    }

    /// Like [`Self::enqueue`], for writes whose failure must never be
    /// lost. When the enqueueing view is gone by the time the write
    /// fails (its tab closed), the failure is noted on the shared
    /// [`CriticalErrors`] state so the surviving visible Library or the
    /// exit drain still surfaces it.
    pub(crate) fn enqueue_critical<V: 'static>(
        &self,
        cx: &mut Context<V>,
        path: PathBuf,
        error_prefix: &'static str,
        work: impl FnOnce() -> io::Result<()> + Send + 'static,
        on_success: impl Fn(&mut V, &mut Context<V>) + Send + Sync + 'static,
        report_error: impl Fn(&mut V, &mut Context<V>, String) + Send + Sync + 'static,
    ) {
        let (on_success, on_error) = bind_callbacks(cx, on_success, report_error);
        self.enqueue_job(
            cx,
            path,
            Job {
                work: Box::new(work),
                error_prefix,
                critical: true,
                on_success: Some(on_success),
                on_error,
            },
        );
    }

    fn enqueue_job<V: 'static>(&self, cx: &mut Context<V>, path: PathBuf, job: Job) {
        let lane = {
            let mut lanes = self.lanes.lock().expect("persistence lanes");
            lanes
                .entry(path)
                .or_insert_with(|| Arc::new(Mutex::new(LaneState::default())))
                .clone()
        };
        let start_worker = {
            let mut state = lane.lock().expect("persistence lane");
            state.pending = Some(job);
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
        let waiters = self.drain_waiters.clone();
        let critical_errors = self.critical_errors.clone();
        cx.spawn(async move |_, cx| {
            run_lane(cx, lane, executor, waiters, critical_errors).await;
        })
        .detach();
    }
}

/// Bind both job callbacks to the enqueueing entity up front, so a job queued
/// behind a running one still reports through its own closures when the lane
/// worker reaches it.
fn bind_callbacks<V: 'static>(
    cx: &mut Context<V>,
    on_success: impl Fn(&mut V, &mut Context<V>) + Send + Sync + 'static,
    report_error: impl Fn(&mut V, &mut Context<V>, String) + Send + Sync + 'static,
) -> (SuccessCallback, ErrorCallback) {
    let success_view = cx.weak_entity();
    let on_success: SuccessCallback = Box::new(move |app: &mut AsyncApp| {
        let _ = success_view.update(app, |view, cx| on_success(view, cx));
    });
    let error_view = cx.weak_entity();
    let on_error: ErrorCallback = Box::new(move |app: &mut AsyncApp, message: String| {
        error_view
            .update(app, |view, cx| report_error(view, cx, message))
            .is_ok()
    });
    (on_success, on_error)
}

async fn run_lane(
    cx: &mut AsyncApp,
    lane: Arc<Mutex<LaneState>>,
    executor: gpui::BackgroundExecutor,
    drain_waiters: Arc<Mutex<Vec<Waker>>>,
    critical_errors: Arc<Mutex<CriticalErrors>>,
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
        let Job {
            work,
            error_prefix,
            critical,
            on_success,
            on_error,
        } = job;
        let result = executor.spawn(async move { work() }).await;
        match result {
            Ok(()) => {
                if let Some(on_success) = on_success {
                    on_success(cx);
                }
            }
            Err(error) => {
                // A newer write is already queued for this path; its outcome
                // supersedes this failure, so only report a failure that is
                // still the latest word on the file — through this job's own
                // callback, which captured its enqueueing entity and context.
                let superseded = lane.lock().expect("persistence lane").pending.is_some();
                if !superseded {
                    let message = format!("{error_prefix} {error}");
                    let delivered = on_error(cx, message.clone());
                    if !delivered && critical {
                        // The enqueueing tab closed before the write failed.
                        // A critical failure must still reach the surviving
                        // visible Library or the exit drain through the
                        // shared state, or the user never learns the write
                        // failed.
                        critical_errors
                            .lock()
                            .expect("persistence critical errors")
                            .note(message);
                    }
                }
            }
        }
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{Context, TestAppContext, Window, div, prelude::*};
    use std::path::Path;

    struct Probe;

    impl gpui::Render for Probe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[gpui::test]
    fn replacement_queued_behind_a_running_write_supersedes_the_middle_job(
        cx: &mut TestAppContext,
    ) {
        cx.update(initialize_app);
        let records = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let mut probe = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|_| Probe);
            probe = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        cx.run_until_parked();
        let probe = probe.unwrap();
        let persistence = AsyncPersistence::default();
        let path = PathBuf::from("probe-persistence.json");
        macro_rules! enqueue_job {
            ($label:expr) => {{
                let records = records.clone();
                cx.update(|_, app| {
                    probe.update(app, |_, pcx| {
                        persistence.enqueue(
                            pcx,
                            path.clone(),
                            "probe",
                            move || {
                                records.lock().unwrap().push($label);
                                Ok(())
                            },
                            |_, _| {},
                            |_, _, _| {},
                        );
                    });
                });
            }};
        }

        enqueue_job!("first");
        // Tick the executor until the lane worker has taken the first
        // job (running, nothing pending): it is now in flight, with its
        // background work not yet run.
        let lane_started = |persistence: &AsyncPersistence, path: &Path| {
            persistence
                .lanes
                .lock()
                .unwrap()
                .get(path)
                .is_some_and(|lane| {
                    let state = lane.lock().unwrap();
                    state.running && state.pending.is_none()
                })
        };
        for _ in 0..32 {
            if lane_started(&persistence, &path) {
                break;
            }
            cx.executor().tick();
        }
        assert!(lane_started(&persistence, &path), "first job never started");

        // Two replacements queued behind the running write: only the
        // latest may execute after it.
        enqueue_job!("middle");
        enqueue_job!("last");
        cx.run_until_parked();
        assert_eq!(
            *records.lock().unwrap(),
            ["first", "last"],
            "coalesced middle write must never execute"
        );
    }

    /// Poll one `drain` future once with the given waker.
    fn poll_drain(
        drain: &mut std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
        waker: &Waker,
    ) -> Poll<()> {
        let mut context = std::task::Context::from_waker(waker);
        drain.as_mut().poll(&mut context)
    }

    #[test]
    fn drain_while_idle_registers_no_waker() {
        let persistence = AsyncPersistence::default();
        let mut drain = std::pin::pin!(persistence.drain());
        assert!(poll_drain(&mut drain, Waker::noop()).is_ready());
        assert!(
            persistence.drain_waiters.lock().unwrap().is_empty(),
            "an idle drain must not leave a stale waker behind"
        );
    }

    struct CountWake(std::sync::atomic::AtomicUsize);

    impl std::task::Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn drain_waiter_is_woken_when_the_last_lane_finishes() {
        let persistence = AsyncPersistence::default();
        let lane = Arc::new(Mutex::new(LaneState {
            pending: None,
            running: true,
        }));
        persistence
            .lanes
            .lock()
            .unwrap()
            .insert(PathBuf::from("drain-lane.json"), lane.clone());
        let wake = Arc::new(CountWake(std::sync::atomic::AtomicUsize::new(0)));
        let waker = Waker::from(wake.clone());
        let mut drain = std::pin::pin!(persistence.drain());
        assert!(poll_drain(&mut drain, &waker).is_pending());
        assert_eq!(persistence.drain_waiters.lock().unwrap().len(), 1);

        // What `run_lane` does when its last job finishes.
        lane.lock().unwrap().running = false;
        let waiters = std::mem::take(&mut *persistence.drain_waiters.lock().unwrap());
        assert_eq!(waiters.len(), 1);
        for waiter in waiters {
            waiter.wake();
        }
        assert_eq!(wake.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(poll_drain(&mut drain, &waker).is_ready());
        assert!(persistence.drain_waiters.lock().unwrap().is_empty());
    }

    #[gpui::test]
    fn critical_error_from_a_closed_tab_reaches_the_shared_writer(cx: &mut TestAppContext) {
        cx.update(initialize_app);
        let persistence = AsyncPersistence::default();
        cx.update(|app| {
            for (path, critical) in [
                ("critical-from-closed-tab.json", true),
                ("best-effort-from-closed-tab.json", false),
            ] {
                let view = app.new(|_| Probe);
                view.update(app, |_, pcx| {
                    let enqueue = |pcx: &mut Context<Probe>| {
                        if critical {
                            persistence.enqueue_critical(
                                pcx,
                                PathBuf::from(path),
                                "probe",
                                || Err(io::Error::other("disk full")),
                                |_, _| {},
                                |_, _, _| unreachable!("the view is gone"),
                            );
                        } else {
                            persistence.enqueue(
                                pcx,
                                PathBuf::from(path),
                                "probe",
                                || Err(io::Error::other("disk full")),
                                |_, _| {},
                                |_, _, _| unreachable!("the view is gone"),
                            );
                        }
                    };
                    enqueue(pcx);
                });
                // The tab closes before its background write fails.
                drop(view);
            }
        });
        cx.run_until_parked();
        assert_eq!(
            persistence.critical_error_serial(),
            1,
            "only the critical write's lost error may enter the shared state"
        );
        assert_eq!(
            persistence.take_critical_errors(),
            ["probe disk full"],
            "the closed tab's critical failure must survive for the visible Library"
        );
        assert!(!persistence.has_critical_errors());
    }
}
