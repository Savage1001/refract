use crate::provider_error::ProviderError;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// How long a warm provider process may sit idle between turns before the
/// pool reclaims it.
pub const WARM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Identity of a warm slot: one live provider process per project and
/// provider/mode. A turn whose key differs never reuses the stored process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WarmKey {
    project_root: PathBuf,
    provider: String,
}

impl WarmKey {
    pub fn new(project_root: &Path, provider: impl Into<String>) -> Self {
        Self {
            project_root: project_root.to_path_buf(),
            provider: provider.into(),
        }
    }
}

/// A provider process that can survive between turns. Dropping the session
/// must terminate its process tree.
pub trait WarmSession: Send {
    fn is_alive(&mut self) -> bool {
        true
    }

    /// Unix process-group id of the session's process tree, when it runs
    /// in its own group (ours is spawned with `process_group(0)`, so the
    /// group id is the leader pid). Lets the pool stop a session that is
    /// currently checked out by a running turn — dropping the stored
    /// entry alone cannot reach it. `None` when not applicable.
    fn process_group(&self) -> Option<i32> {
        None
    }
}

struct WarmEntry<S> {
    key: WarmKey,
    session: S,
    last_used: Instant,
}

struct PoolInner<S> {
    entry: Option<WarmEntry<S>>,
    generation: u64,
    next_checkout_token: u64,
    checked_out_groups: HashMap<u64, i32>,
    shut_down: bool,
}

impl<S> PoolInner<S> {
    fn insert_checked_out_group(&mut self, group: i32) -> u64 {
        let token = self.next_checkout_token;
        self.next_checkout_token = self.next_checkout_token.wrapping_add(1);
        self.checked_out_groups.insert(token, group);
        token
    }
}

/// Project-scoped pool holding at most one warm provider process.
///
/// A checked-out session is owned by the running turn. [`Self::invalidate`]
/// bumps the generation, so a session checked out before an invalidation
/// (project switch, provider change) is discarded on check-in instead of
/// resurrecting a stale process. A background reaper drops the stored
/// process once it has been idle for the configured timeout; checkout
/// applies the same expiry lazily.
pub struct WarmAssistantPool<S: WarmSession> {
    inner: Arc<Mutex<PoolInner<S>>>,
    idle_timeout: Duration,
}

impl<S: WarmSession + 'static> WarmAssistantPool<S> {
    pub fn new(idle_timeout: Duration) -> Self {
        let inner = Arc::new(Mutex::new(PoolInner {
            entry: None,
            generation: 0,
            next_checkout_token: 0,
            checked_out_groups: HashMap::new(),
            shut_down: false,
        }));
        spawn_reaper(&inner, idle_timeout);
        Self {
            inner,
            idle_timeout,
        }
    }
}

impl<S: WarmSession> WarmAssistantPool<S> {
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, PoolInner<S>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn generation(&self) -> u64 {
        self.lock_inner().generation
    }

    /// Take the stored session when it matches `key`, has not expired, and
    /// is still alive. A mismatched, expired, or dead entry is dropped.
    fn checkout(&self, key: &WarmKey) -> Option<(S, u64, Option<u64>)> {
        let mut discarded = None;
        let checked_out = {
            let mut inner = self.lock_inner();
            let generation = inner.generation;
            if inner.shut_down {
                discarded = inner.entry.take().map(|entry| entry.session);
                None
            } else {
                match inner.entry.take() {
                    Some(mut entry) => {
                        let usable = entry.key == *key
                            && !expired(entry.last_used, self.idle_timeout, Instant::now())
                            && entry.session.is_alive();
                        if usable {
                            let token = entry
                                .session
                                .process_group()
                                .map(|group| inner.insert_checked_out_group(group));
                            Some((entry.session, generation, token))
                        } else {
                            discarded = Some(entry.session);
                            None
                        }
                    }
                    None => None,
                }
            }
        };
        drop(discarded);
        checked_out
    }

    fn checkin(&self, key: &WarmKey, session: S, generation: u64) {
        let mut session = Some(session);
        {
            let mut inner = self.lock_inner();
            if inner.generation == generation
                && inner.entry.is_none()
                && session.as_mut().is_some_and(WarmSession::is_alive)
            {
                inner.entry = Some(WarmEntry {
                    key: key.clone(),
                    session: session.take().expect("checked alive above"),
                    last_used: Instant::now(),
                });
            }
        }
        drop(session);
    }

    fn is_shut_down(&self) -> bool {
        self.lock_inner().shut_down
    }

    /// Record the checked-out session's process group so [`Self::shutdown`]
    /// can stop it mid-turn. Returns `None` (storing nothing) after
    /// shutdown, so a session spawned concurrently with shutdown is
    /// discarded by the caller instead of orphaned.
    fn track_checked_out(&self, token: Option<u64>, group: Option<i32>) -> Option<Option<u64>> {
        let mut inner = self.lock_inner();
        if inner.shut_down {
            if let Some(token) = token {
                inner.checked_out_groups.remove(&token);
            }
            return None;
        }
        if token.is_some() {
            return Some(token);
        }
        let token = group.map(|group| inner.insert_checked_out_group(group));
        Some(token)
    }

    fn untrack_checked_out(&self, token: Option<u64>) {
        if let Some(token) = token {
            self.lock_inner().checked_out_groups.remove(&token);
        }
    }

    /// Tear down the warm process immediately and prevent any session
    /// currently checked out by a turn from being stored again.
    pub fn invalidate(&self) {
        let discarded = {
            let mut inner = self.lock_inner();
            inner.generation = inner.generation.wrapping_add(1);
            inner.entry.take().map(|entry| entry.session)
        };
        drop(discarded);
    }

    /// App-quit teardown: invalidate, and also stop the process trees of all
    /// sessions currently checked out by running turns. Shutdown is
    /// terminal — checkout and spawn refuse afterwards, and a session
    /// whose spawn raced shutdown is discarded by `with_warm_session`
    /// instead of orphaned. The pool cannot
    /// drop those sessions (the turns own them), and on Unix they run in their
    /// own process groups, so signal each group directly; the turns then
    /// fail their connection reads and drop their handles. On Windows the
    /// job object terminates the tree once handles close at exit.
    pub fn shutdown(&self) {
        let (discarded, groups) = {
            let mut inner = self.lock_inner();
            inner.shut_down = true;
            inner.generation = inner.generation.wrapping_add(1);
            let discarded = inner.entry.take().map(|entry| entry.session);
            let groups: Vec<i32> = inner
                .checked_out_groups
                .drain()
                .map(|(_, group)| group)
                .collect();
            (discarded, groups)
        };
        drop(discarded);
        for group in groups {
            kill_process_group(Some(group));
        }
    }

    /// Drop the stored session when it expired at `now`. Returns whether a
    /// session was reclaimed.
    pub fn reap_expired_at(&self, now: Instant) -> bool {
        let discarded = {
            let mut inner = self.lock_inner();
            take_expired(&mut inner, self.idle_timeout, now)
        };
        let reclaimed = discarded.is_some();
        drop(discarded);
        reclaimed
    }

    pub fn has_warm_for(&self, key: &WarmKey) -> bool {
        let inner = self.lock_inner();
        inner.entry.as_ref().is_some_and(|entry| {
            entry.key == *key && !expired(entry.last_used, self.idle_timeout, Instant::now())
        })
    }
}

impl<S: WarmSession + 'static> Default for WarmAssistantPool<S> {
    fn default() -> Self {
        Self::new(WARM_IDLE_TIMEOUT)
    }
}

fn kill_process_group(group: Option<i32>) {
    #[cfg(unix)]
    if let Some(group) = group
        && let Some(pid) = rustix::process::Pid::from_raw(group)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(not(unix))]
    let _ = group;
}

fn expired(last_used: Instant, idle_timeout: Duration, now: Instant) -> bool {
    now.saturating_duration_since(last_used) >= idle_timeout
}

/// Take the stored session out when it has expired at `now`. Shared by the
/// background reaper and [`WarmAssistantPool::reap_expired_at`].
fn take_expired<S>(inner: &mut PoolInner<S>, idle_timeout: Duration, now: Instant) -> Option<S> {
    match &inner.entry {
        Some(entry) if expired(entry.last_used, idle_timeout, now) => {
            inner.entry.take().map(|entry| entry.session)
        }
        _ => None,
    }
}

fn spawn_reaper<S: WarmSession + 'static>(
    inner: &Arc<Mutex<PoolInner<S>>>,
    idle_timeout: Duration,
) {
    let weak: Weak<Mutex<PoolInner<S>>> = Arc::downgrade(inner);
    let poll = (idle_timeout / 4).clamp(Duration::from_millis(10), Duration::from_secs(30));
    let _ = thread::Builder::new()
        .name("refract-warm-assistant-reaper".into())
        .spawn(move || {
            loop {
                thread::sleep(poll);
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let discarded = {
                    let mut inner = inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    take_expired(&mut inner, idle_timeout, Instant::now())
                };
                drop(discarded);
            }
        });
}

struct CheckoutGuard<'a, S: WarmSession> {
    pool: &'a WarmAssistantPool<S>,
    token: Option<u64>,
}

impl<S: WarmSession> Drop for CheckoutGuard<'_, S> {
    fn drop(&mut self) {
        self.pool.untrack_checked_out(self.token.take());
    }
}

/// Run one turn on the warm session for `key`, spawning a fresh process
/// when the pool holds none (or holds a stale one). The session is kept
/// for the next turn only when the turn succeeded and was not cancelled;
/// any error, cancellation, or dead process tears it down so the next turn
/// falls back to a fresh process.
pub fn with_warm_session<S: WarmSession, R>(
    pool: &WarmAssistantPool<S>,
    key: &WarmKey,
    spawn: impl FnOnce() -> Result<S, ProviderError>,
    run: impl FnOnce(&mut S) -> Result<R, ProviderError>,
    cancel: &AtomicBool,
) -> Result<R, ProviderError> {
    let (mut session, generation, checkout_token) = match pool.checkout(key) {
        Some(checked_out) => checked_out,
        // Capture the generation before spawning: an invalidation during
        // the (slow) spawn must still discard the fresh session.
        None => {
            if pool.is_shut_down() {
                return Err(ProviderError::cancelled());
            }
            let generation = pool.generation();
            (spawn()?, generation, None)
        }
    };
    // Track (spawn path; checkout already recorded it) so pool shutdown
    // can stop this process tree even while the turn owns the session.
    // If shutdown raced the spawn, it could not see this group yet:
    // discard the fresh session instead of orphaning its process.
    let group = if checkout_token.is_some() {
        None
    } else if session.is_alive() {
        session.process_group()
    } else {
        None
    };
    let Some(token) = pool.track_checked_out(checkout_token, group) else {
        drop(session);
        return Err(ProviderError::cancelled());
    };
    let guard = CheckoutGuard { pool, token };
    let result = run(&mut session);
    drop(guard);
    match result {
        Ok(value) => {
            if !cancel.load(Ordering::Acquire) && session.is_alive() {
                pool.checkin(key, session, generation);
            }
            Ok(value)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct MockCounters {
        spawned: AtomicUsize,
        dropped: AtomicUsize,
    }

    struct MockSession {
        id: usize,
        alive: Arc<AtomicBool>,
        counters: Arc<MockCounters>,
        group: Option<i32>,
    }

    impl WarmSession for MockSession {
        fn is_alive(&mut self) -> bool {
            self.alive.load(Ordering::Acquire)
        }

        fn process_group(&self) -> Option<i32> {
            self.group
        }
    }

    impl Drop for MockSession {
        fn drop(&mut self) {
            self.counters.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Mock provider's spawn: each new process gets the next id.
    fn spawn_mock(counters: &Arc<MockCounters>) -> impl Fn() -> Result<MockSession, ProviderError> {
        let counters = counters.clone();
        move || {
            let id = counters.spawned.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(MockSession {
                id,
                alive: Arc::new(AtomicBool::new(true)),
                counters: counters.clone(),
                group: None,
            })
        }
    }

    fn key(project: &str) -> WarmKey {
        WarmKey::new(Path::new(project), "mock-provider")
    }

    #[test]
    fn two_sequential_turns_reuse_one_process() {
        let counters = Arc::new(MockCounters::default());
        let pool = WarmAssistantPool::new(Duration::from_secs(60));
        let cancel = AtomicBool::new(false);
        let first = with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| Ok(session.id),
            &cancel,
        )
        .unwrap();
        let second = with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| Ok(session.id),
            &cancel,
        )
        .unwrap();
        assert_eq!(first, 1);
        assert_eq!(second, 1);
        assert_eq!(counters.spawned.load(Ordering::SeqCst), 1);
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 0);
        assert!(pool.has_warm_for(&key("project-a")));
    }

    #[test]
    fn a_cancelled_turn_tears_the_process_down() {
        let counters = Arc::new(MockCounters::default());
        let pool = WarmAssistantPool::new(Duration::from_secs(60));
        let cancel = AtomicBool::new(false);
        let first = with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| {
                cancel.store(true, Ordering::Release);
                Ok(session.id)
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(first, 1);
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 1);
        assert!(!pool.has_warm_for(&key("project-a")));

        let cancel = AtomicBool::new(false);
        let second = with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| Ok(session.id),
            &cancel,
        )
        .unwrap();
        assert_eq!(second, 2);
    }

    #[test]
    fn an_errored_turn_tears_the_process_down() {
        let counters = Arc::new(MockCounters::default());
        let pool = WarmAssistantPool::new(Duration::from_secs(60));
        let cancel = AtomicBool::new(false);
        let error = with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |_| Err::<usize, ProviderError>(ProviderError::protocol("provider exploded")),
            &cancel,
        )
        .unwrap_err();
        assert_eq!(error.message(), "provider exploded");
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 1);
        assert!(!pool.has_warm_for(&key("project-a")));

        let second = with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| Ok(session.id),
            &cancel,
        )
        .unwrap();
        assert_eq!(second, 2);
    }

    #[test]
    fn a_different_project_never_reuses_the_warm_process() {
        let counters = Arc::new(MockCounters::default());
        let pool = WarmAssistantPool::new(Duration::from_secs(60));
        let cancel = AtomicBool::new(false);
        let first = with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| Ok(session.id),
            &cancel,
        )
        .unwrap();
        let second = with_warm_session(
            &pool,
            &key("project-b"),
            spawn_mock(&counters),
            |session| Ok(session.id),
            &cancel,
        )
        .unwrap();
        assert_eq!((first, second), (1, 2));
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 1);
        assert!(!pool.has_warm_for(&key("project-a")));
        assert!(pool.has_warm_for(&key("project-b")));
    }

    #[test]
    fn invalidation_during_a_turn_prevents_checkin() {
        let counters = Arc::new(MockCounters::default());
        let pool = Arc::new(WarmAssistantPool::new(Duration::from_secs(60)));
        let cancel = AtomicBool::new(false);
        let invalidating_pool = pool.clone();
        let result = with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| {
                invalidating_pool.invalidate();
                Ok(session.id)
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(result, 1);
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 1);
        assert!(!pool.has_warm_for(&key("project-a")));
    }

    #[test]
    fn shutdown_before_spawn_prevents_spawning() {
        let pool: WarmAssistantPool<MockSession> = WarmAssistantPool::new(Duration::from_secs(60));
        pool.shutdown();
        let cancel = AtomicBool::new(false);
        let error = with_warm_session(
            &pool,
            &key("project-a"),
            || panic!("must not spawn after shutdown"),
            |_: &mut MockSession| -> Result<usize, ProviderError> {
                panic!("must not run after shutdown")
            },
            &cancel,
        )
        .unwrap_err();
        assert_eq!(
            error.kind(),
            crate::provider_error::ProviderErrorKind::Cancelled
        );
    }

    #[test]
    fn shutdown_during_spawn_discards_the_fresh_session() {
        let counters = Arc::new(MockCounters::default());
        let pool = Arc::new(WarmAssistantPool::new(Duration::from_secs(60)));
        let cancel = AtomicBool::new(false);
        let base_spawn = spawn_mock(&counters);
        let shutting_pool = pool.clone();
        let error = with_warm_session(
            &pool,
            &key("project-a"),
            move || {
                shutting_pool.shutdown();
                base_spawn()
            },
            |_: &mut MockSession| -> Result<usize, ProviderError> {
                panic!("turn must not run on a session spawned into shutdown")
            },
            &cancel,
        )
        .unwrap_err();
        assert_eq!(
            error.kind(),
            crate::provider_error::ProviderErrorKind::Cancelled
        );
        assert_eq!(counters.spawned.load(Ordering::SeqCst), 1);
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 1);
        assert!(!pool.has_warm_for(&key("project-a")));
    }

    #[test]
    fn an_idle_session_is_reaped_after_the_timeout() {
        let counters = Arc::new(MockCounters::default());
        let pool = WarmAssistantPool::new(Duration::from_secs(30));
        let cancel = AtomicBool::new(false);
        with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| Ok(session.id),
            &cancel,
        )
        .unwrap();
        assert!(pool.has_warm_for(&key("project-a")));
        assert!(!pool.reap_expired_at(Instant::now()));
        assert!(pool.reap_expired_at(Instant::now() + Duration::from_secs(31)));
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 1);
        assert!(!pool.has_warm_for(&key("project-a")));
    }

    #[test]
    fn a_session_that_died_between_turns_is_not_reused() {
        let counters = Arc::new(MockCounters::default());
        let pool = WarmAssistantPool::new(Duration::from_secs(60));
        let cancel = AtomicBool::new(false);
        let alive = Arc::new(AtomicBool::new(true));
        let alive_clone = alive.clone();
        with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| {
                session.alive = alive_clone;
                Ok(session.id)
            },
            &cancel,
        )
        .unwrap();
        // The still-alive session was checked in; simulate its death while idle.
        alive.store(false, Ordering::Release);
        let second = with_warm_session(
            &pool,
            &key("project-a"),
            spawn_mock(&counters),
            |session| Ok(session.id),
            &cancel,
        )
        .unwrap();
        assert_eq!(second, 2);
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_kills_a_checked_out_process_group() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let counters = Arc::new(MockCounters::default());
        let pool = Arc::new(WarmAssistantPool::new(Duration::from_secs(60)));
        let cancel = AtomicBool::new(false);
        let group_counters = counters.clone();
        let shutting_pool = pool.clone();
        let result = with_warm_session(
            &pool,
            &key("project-a"),
            move || {
                group_counters.spawned.fetch_add(1, Ordering::SeqCst);
                Ok(MockSession {
                    id: 1,
                    alive: Arc::new(AtomicBool::new(true)),
                    counters: group_counters.clone(),
                    group: Some(pid),
                })
            },
            |session| {
                shutting_pool.shutdown();
                Ok(session.id)
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(result, 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "checked-out process group was not stopped by shutdown"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_kills_overlapping_checked_out_process_groups() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let wait_exited = |child: &mut std::process::Child, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if child.try_wait().unwrap().is_some() {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "{label} was not stopped by shutdown"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        };

        // Case 1: shutdown while both overlapping checkouts are active.
        let mut child_a = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut child_b = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid_a = child_a.id() as i32;
        let pid_b = child_b.id() as i32;
        let counters = Arc::new(MockCounters::default());
        let pool = Arc::new(WarmAssistantPool::new(Duration::from_secs(60)));
        let cancel = AtomicBool::new(false);
        let c1 = counters.clone();
        let c2 = counters.clone();
        let pool_inner = pool.clone();
        with_warm_session(
            &pool,
            &key("project-a"),
            move || {
                c1.spawned.fetch_add(1, Ordering::SeqCst);
                Ok(MockSession {
                    id: 1,
                    alive: Arc::new(AtomicBool::new(true)),
                    counters: c1,
                    group: Some(pid_a),
                })
            },
            |_| {
                with_warm_session(
                    &pool_inner,
                    &key("project-b"),
                    move || {
                        c2.spawned.fetch_add(1, Ordering::SeqCst);
                        Ok(MockSession {
                            id: 2,
                            alive: Arc::new(AtomicBool::new(true)),
                            counters: c2,
                            group: Some(pid_b),
                        })
                    },
                    |_| {
                        pool_inner.shutdown();
                        Ok(())
                    },
                    &cancel,
                )
            },
            &cancel,
        )
        .unwrap();
        wait_exited(&mut child_a, "first overlapping process group");
        wait_exited(&mut child_b, "second overlapping process group");
        assert!(pool.lock_inner().checked_out_groups.is_empty());

        // Case 2: second checkout exits first, then shutdown still kills the first.
        let mut child_a = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut child_b = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid_a = child_a.id() as i32;
        let pid_b = child_b.id() as i32;
        let counters = Arc::new(MockCounters::default());
        let pool = Arc::new(WarmAssistantPool::new(Duration::from_secs(60)));
        let c1 = counters.clone();
        let c2 = counters.clone();
        let pool_inner = pool.clone();
        with_warm_session(
            &pool,
            &key("project-a"),
            move || {
                c1.spawned.fetch_add(1, Ordering::SeqCst);
                Ok(MockSession {
                    id: 1,
                    alive: Arc::new(AtomicBool::new(true)),
                    counters: c1,
                    group: Some(pid_a),
                })
            },
            |_| {
                with_warm_session(
                    &pool_inner,
                    &key("project-b"),
                    move || {
                        c2.spawned.fetch_add(1, Ordering::SeqCst);
                        Ok(MockSession {
                            id: 2,
                            alive: Arc::new(AtomicBool::new(true)),
                            counters: c2,
                            group: Some(pid_b),
                        })
                    },
                    |_| Ok(()),
                    &cancel,
                )?;
                assert_eq!(pool_inner.lock_inner().checked_out_groups.len(), 1);
                pool_inner.shutdown();
                Ok(())
            },
            &cancel,
        )
        .unwrap();
        wait_exited(
            &mut child_a,
            "first process group after second exited first",
        );
        let _ = child_b.kill();
        let _ = child_b.wait();
        assert!(pool.lock_inner().checked_out_groups.is_empty());
    }

    #[test]
    fn dead_spawned_session_is_not_tracked_in_checked_out_groups() {
        let counters = Arc::new(MockCounters::default());
        let pool = Arc::new(WarmAssistantPool::new(Duration::from_secs(60)));
        let cancel = AtomicBool::new(false);
        let c1 = counters.clone();
        let pool_inner = pool.clone();
        with_warm_session(
            &pool,
            &key("project-a"),
            move || {
                Ok(MockSession {
                    id: 1,
                    alive: Arc::new(AtomicBool::new(false)),
                    counters: c1,
                    group: Some(999_999),
                })
            },
            |_| {
                assert!(pool_inner.lock_inner().checked_out_groups.is_empty());
                Ok(())
            },
            &cancel,
        )
        .unwrap();
    }
}
