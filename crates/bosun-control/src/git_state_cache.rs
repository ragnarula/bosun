//! The newest `git_state` read of each working copy. A read runs git on the
//! node, which takes long in a large repository, so a read runs only when
//! there is no value yet, when a request needs the working copy as it is
//! now, or when a tool call may have changed the working copy and the last
//! read started at least `MIN_READ_INTERVAL` ago. One working copy never has
//! two reads at once.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use bosun_common::git_state::GitState;
use bosun_common::session::Session;
use bosun_store::team_store::TeamId;

/// The shortest time between two reads of a working copy that agents keep
/// changing. The reader's own requests are not held to it.
pub const MIN_READ_INTERVAL: Duration = Duration::from_secs(15);

/// A working copy nobody asked about for this long is dropped, so the cache
/// holds only the working copies the reader is looking at.
const FORGET_AFTER: Duration = Duration::from_secs(10 * 60);

/// The team, node and directory a session works in. A child that works in
/// its parent's working copy has its parent's node and directory. Node names
/// are unique only within a team.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkingCopy {
    pub team: TeamId,
    pub node: String,
    pub dir: String,
}

impl WorkingCopy {
    pub fn of(team: &TeamId, session: &Session) -> Self {
        Self {
            team: team.clone(),
            node: session.node.clone(),
            dir: session.dir.clone(),
        }
    }
}

/// One read of a working copy.
#[derive(Debug)]
pub struct GitRead {
    pub git: GitState,
    /// When the read started, in milliseconds since the unix epoch.
    pub read_at_ms: u64,
}

/// How new the read a request answers with must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// The cached read, read again only when it is stale and old enough.
    Cached,
    /// A read that started after the request arrived.
    Now,
}

#[derive(Default)]
pub struct GitStateCache {
    copies: Mutex<HashMap<WorkingCopy, Arc<Copy>>>,
}

#[derive(Default)]
struct Copy {
    state: Mutex<CopyState>,
    /// Held while a read of this working copy runs.
    reading: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct CopyState {
    value: Option<Arc<GitRead>>,
    /// When the read that gave `value` started.
    value_started: Option<Instant>,
    /// Counts the calls that may have changed the working copy.
    changes: u64,
    /// `changes` when the read that gave `value` started. A change during a
    /// read leaves the value stale.
    changes_read: u64,
    /// When the newest read started, whether it succeeded or not. None also
    /// makes a stale value due at once.
    read_started: Option<Instant>,
    /// Counts the reads that gave a value, so a request that waited for a
    /// running read can tell whether it gave one.
    reads: u64,
    asked_at: Option<Instant>,
}

impl CopyState {
    /// The value, unless a read of it is due at `now`.
    fn current(&self, now: Instant) -> Option<Arc<GitRead>> {
        let value = self.value.as_ref()?;
        let stale = self.changes != self.changes_read;
        let waited = self
            .read_started
            .is_none_or(|started| now.saturating_duration_since(started) >= MIN_READ_INTERVAL);
        (!stale || !waited).then(|| value.clone())
    }
}

impl GitStateCache {
    /// The working copy's read for a request that arrived at `now`. `read`
    /// runs git on the node, and is awaited only when a read is due and none
    /// is running. While another request's read runs, a `Cached` request
    /// with a value answers it at once, one with no value waits for that
    /// read, and a `Now` request waits for it and takes it only if it
    /// started after `now`. A failed read leaves the cached value in place.
    ///
    /// A read is recorded as started at the arrival time of the request that
    /// runs it, which is earlier when that request first waited for another
    /// read.
    pub async fn read<E>(
        &self,
        copy: WorkingCopy,
        now: Instant,
        freshness: Freshness,
        read: impl Future<Output = Result<GitRead, E>>,
    ) -> Result<Arc<GitRead>, E> {
        let entry = self.entry(copy, now);
        let reads_before = {
            let state = entry.state.lock().unwrap();
            if freshness == Freshness::Cached
                && let Some(value) = state.current(now)
            {
                return Ok(value);
            }
            state.reads
        };
        let reading = match entry.reading.try_lock() {
            Ok(reading) => reading,
            Err(_) => {
                if freshness == Freshness::Cached
                    && let Some(value) = entry.state.lock().unwrap().value.clone()
                {
                    return Ok(value);
                }
                entry.reading.lock().await
            }
        };
        let changes_at_start = {
            let mut state = entry.state.lock().unwrap();
            let new_enough = match freshness {
                Freshness::Cached => true,
                Freshness::Now => state.value_started.is_some_and(|started| started >= now),
            };
            if state.reads != reads_before
                && new_enough
                && let Some(value) = &state.value
            {
                return Ok(value.clone());
            }
            state.read_started = Some(now);
            state.changes
        };
        let value = Arc::new(read.await?);
        let mut state = entry.state.lock().unwrap();
        state.value = Some(value.clone());
        state.value_started = Some(now);
        state.changes_read = changes_at_start;
        state.reads += 1;
        drop(reading);
        Ok(value)
    }

    /// An agent's tool call may have changed the working copy. The next
    /// request reads it again once `MIN_READ_INTERVAL` has passed since the
    /// last read started.
    pub fn agent_changed(&self, copy: &WorkingCopy) {
        if let Some(entry) = self.copies.lock().unwrap().get(copy) {
            entry.state.lock().unwrap().changes += 1;
        }
    }

    /// Calls `agent_changed` when the guard drops: when the tool call it
    /// covers ends, fails, or is dropped by an interrupt.
    pub fn agent_change_guard(self: &Arc<Self>, copy: WorkingCopy) -> AgentChangeGuard {
        AgentChangeGuard {
            cache: self.clone(),
            copy,
        }
    }

    /// The reader changed the working copy, as with a push. The next request
    /// reads it again at once.
    pub fn reader_changed(&self, copy: &WorkingCopy) {
        if let Some(entry) = self.copies.lock().unwrap().get(copy) {
            let mut state = entry.state.lock().unwrap();
            state.changes += 1;
            state.read_started = None;
        }
    }

    fn entry(&self, copy: WorkingCopy, now: Instant) -> Arc<Copy> {
        let mut copies = self.copies.lock().unwrap();
        copies.retain(|_, entry| {
            Arc::strong_count(entry) > 1
                || entry
                    .state
                    .lock()
                    .unwrap()
                    .asked_at
                    .is_some_and(|asked| now.saturating_duration_since(asked) < FORGET_AFTER)
        });
        let entry = copies.entry(copy).or_default().clone();
        entry.state.lock().unwrap().asked_at = Some(now);
        entry
    }
}

/// Marks a working copy changed by an agent when dropped.
pub struct AgentChangeGuard {
    cache: Arc<GitStateCache>,
    copy: WorkingCopy,
}

impl Drop for AgentChangeGuard {
    fn drop(&mut self) {
        self.cache.agent_changed(&self.copy);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use tokio::sync::oneshot;

    use super::*;

    fn copy() -> WorkingCopy {
        WorkingCopy {
            team: TeamId::trusted("team-a".into()).unwrap(),
            node: "n1".into(),
            dir: "/work".into(),
        }
    }

    /// A read of an empty repository, numbered by `read_at_ms`.
    pub(crate) fn git_read(read_at_ms: u64) -> GitRead {
        GitRead {
            git: GitState {
                root: "/work".into(),
                common_dir: "/work/.git".into(),
                origin: None,
                main_ref: None,
                main: Vec::new(),
                branch: Some("work".into()),
                branch_on_origin: false,
                head: None,
                fork: None,
                ahead: 0,
                behind: 0,
                commits: Vec::new(),
                files: Vec::new(),
                dirty: Vec::new(),
                remote_branches: Vec::new(),
            },
            read_at_ms,
        }
    }

    /// A read that counts its runs and answers with the run's number as
    /// `read_at_ms`.
    struct Reads(AtomicUsize);

    impl Reads {
        fn new() -> Self {
            Self(AtomicUsize::new(0))
        }

        async fn read(&self) -> Result<GitRead, ()> {
            let run = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(git_read(run as u64))
        }

        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    async fn ask(cache: &GitStateCache, reads: &Reads, now: Instant, freshness: Freshness) -> u64 {
        cache
            .read(copy(), now, freshness, reads.read())
            .await
            .unwrap()
            .read_at_ms
    }

    /// How many requests hold the working copy's entry, the map aside.
    fn requests_in(cache: &GitStateCache) -> usize {
        Arc::strong_count(&cache.copies.lock().unwrap()[&copy()]) - 1
    }

    #[tokio::test]
    async fn the_first_request_reads_and_later_ones_answer_from_the_cache() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());

        assert_eq!(ask(&cache, &reads, t0, Freshness::Cached).await, 1);
        for secs in [1, 15, 60, 300] {
            let at = t0 + Duration::from_secs(secs);
            assert_eq!(ask(&cache, &reads, at, Freshness::Cached).await, 1);
        }
        assert_eq!(reads.count(), 1, "nothing changed the working copy");
    }

    #[tokio::test]
    async fn an_agents_change_is_read_once_the_interval_has_passed() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());
        ask(&cache, &reads, t0, Freshness::Cached).await;

        cache.agent_changed(&copy());
        let early = t0 + Duration::from_secs(14);
        assert_eq!(ask(&cache, &reads, early, Freshness::Cached).await, 1);

        let due = t0 + MIN_READ_INTERVAL;
        assert_eq!(ask(&cache, &reads, due, Freshness::Cached).await, 2);
        assert_eq!(
            ask(&cache, &reads, due + MIN_READ_INTERVAL, Freshness::Cached).await,
            2
        );
        assert_eq!(reads.count(), 2);
    }

    #[tokio::test]
    async fn a_dropped_guard_marks_the_working_copy_changed() {
        let cache = Arc::new(GitStateCache::default());
        let (reads, t0) = (Reads::new(), Instant::now());
        ask(&cache, &reads, t0, Freshness::Cached).await;

        drop(cache.agent_change_guard(copy()));
        let due = t0 + MIN_READ_INTERVAL;
        assert_eq!(ask(&cache, &reads, due, Freshness::Cached).await, 2);
    }

    #[tokio::test]
    async fn a_change_in_another_working_copy_reads_nothing_here() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());
        ask(&cache, &reads, t0, Freshness::Cached).await;

        cache.agent_changed(&WorkingCopy {
            team: TeamId::trusted("team-a".into()).unwrap(),
            node: "n1".into(),
            dir: "/elsewhere".into(),
        });
        ask(&cache, &reads, t0 + MIN_READ_INTERVAL, Freshness::Cached).await;
        assert_eq!(reads.count(), 1);
    }

    #[tokio::test]
    async fn the_readers_change_is_read_at_once() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());
        ask(&cache, &reads, t0, Freshness::Cached).await;

        cache.reader_changed(&copy());
        let at = t0 + Duration::from_secs(1);
        assert_eq!(ask(&cache, &reads, at, Freshness::Cached).await, 2);
        assert_eq!(ask(&cache, &reads, at, Freshness::Cached).await, 2);
    }

    #[tokio::test]
    async fn a_request_for_now_reads_at_once() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());
        ask(&cache, &reads, t0, Freshness::Cached).await;

        let at = t0 + Duration::from_secs(1);
        assert_eq!(ask(&cache, &reads, at, Freshness::Now).await, 2);
        assert_eq!(ask(&cache, &reads, at, Freshness::Cached).await, 2);
    }

    #[tokio::test]
    async fn a_failed_read_keeps_the_value_and_waits_the_interval_to_try_again() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());
        ask(&cache, &reads, t0, Freshness::Cached).await;
        cache.agent_changed(&copy());

        let due = t0 + MIN_READ_INTERVAL;
        let failed = cache
            .read(copy(), due, Freshness::Cached, async {
                Err::<GitRead, _>("down")
            })
            .await;
        assert_eq!(failed.unwrap_err(), "down");
        assert_eq!(ask(&cache, &reads, due, Freshness::Cached).await, 1);
        let later = due + MIN_READ_INTERVAL;
        assert_eq!(ask(&cache, &reads, later, Freshness::Cached).await, 2);
    }

    #[tokio::test]
    async fn a_change_during_a_read_leaves_the_value_stale() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());
        let changed_during_read = async {
            cache.agent_changed(&copy());
            reads.read().await
        };
        cache
            .read(copy(), t0, Freshness::Cached, changed_during_read)
            .await
            .unwrap();

        let due = t0 + MIN_READ_INTERVAL;
        assert_eq!(ask(&cache, &reads, due, Freshness::Cached).await, 2);
    }

    #[tokio::test]
    async fn a_cancelled_read_leaves_the_value_stale() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());
        ask(&cache, &reads, t0, Freshness::Cached).await;
        cache.agent_changed(&copy());
        let due = t0 + MIN_READ_INTERVAL;

        let never = std::future::pending::<Result<GitRead, ()>>();
        let cancelled = tokio::time::timeout(
            Duration::from_millis(10),
            cache.read(copy(), due, Freshness::Cached, never),
        )
        .await;
        assert!(cancelled.is_err());

        let later = due + MIN_READ_INTERVAL;
        assert_eq!(ask(&cache, &reads, later, Freshness::Cached).await, 2);
    }

    /// Starts a read at `t0` that waits for the returned sender, and returns
    /// once the read runs.
    async fn running_read(
        cache: &Arc<GitStateCache>,
        reads: &Arc<AtomicUsize>,
        t0: Instant,
    ) -> (
        oneshot::Sender<()>,
        tokio::task::JoinHandle<Result<Arc<GitRead>, ()>>,
    ) {
        let (release, released) = oneshot::channel::<()>();
        let first = tokio::spawn({
            let (cache, reads) = (cache.clone(), reads.clone());
            async move {
                let read = async {
                    reads.fetch_add(1, Ordering::SeqCst);
                    released.await.unwrap();
                    Ok::<_, ()>(git_read(1))
                };
                cache.read(copy(), t0, Freshness::Cached, read).await
            }
        });
        while reads.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        (release, first)
    }

    /// Starts one request at `at` for each of `freshness`, and returns once
    /// each holds the working copy's entry, waiting for the running read.
    async fn waiting_requests(
        cache: &Arc<GitStateCache>,
        reads: &Arc<AtomicUsize>,
        at: Instant,
        freshness: &[Freshness],
    ) -> Vec<tokio::task::JoinHandle<Result<Arc<GitRead>, ()>>> {
        let before = requests_in(cache);
        let waiters: Vec<_> = freshness
            .iter()
            .map(|&freshness| {
                let (cache, reads) = (cache.clone(), reads.clone());
                tokio::spawn(async move {
                    let read = async {
                        let run = reads.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok::<_, ()>(git_read(run as u64))
                    };
                    cache.read(copy(), at, freshness, read).await
                })
            })
            .collect();
        // A request holds the entry from its first step and goes on to wait
        // for the read without an await in between. That holds only on the
        // current-thread runtime that `#[tokio::test]` uses.
        while requests_in(cache) < before + freshness.len() {
            tokio::task::yield_now().await;
        }
        waiters
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_read() {
        let cache = Arc::new(GitStateCache::default());
        let (reads, t0) = (Arc::new(AtomicUsize::new(0)), Instant::now());
        let (release, first) = running_read(&cache, &reads, t0).await;
        let waiters =
            waiting_requests(&cache, &reads, t0, &[Freshness::Cached, Freshness::Now]).await;
        release.send(()).unwrap();

        assert_eq!(first.await.unwrap().unwrap().read_at_ms, 1);
        for waiter in waiters {
            assert_eq!(waiter.await.unwrap().unwrap().read_at_ms, 1);
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_request_for_now_does_not_take_a_read_that_started_before_it() {
        let cache = Arc::new(GitStateCache::default());
        let (reads, t0) = (Arc::new(AtomicUsize::new(0)), Instant::now());
        let (release, first) = running_read(&cache, &reads, t0).await;
        let later = t0 + Duration::from_secs(1);
        let waiters =
            waiting_requests(&cache, &reads, later, &[Freshness::Cached, Freshness::Now]).await;
        release.send(()).unwrap();
        first.await.unwrap().unwrap();

        let answers: Vec<u64> = futures_util::future::join_all(waiters)
            .await
            .into_iter()
            .map(|answer| answer.unwrap().unwrap().read_at_ms)
            .collect();
        assert_eq!(answers, [1, 2]);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_running_read_does_not_hold_up_a_request_with_a_value() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());
        ask(&cache, &reads, t0, Freshness::Cached).await;
        cache.agent_changed(&copy());
        let due = t0 + MIN_READ_INTERVAL;

        let (_release, released) = oneshot::channel::<()>();
        let running = cache.read(copy(), due, Freshness::Cached, async {
            released.await.ok();
            Ok::<_, ()>(git_read(9))
        });
        let answered = async {
            tokio::task::yield_now().await;
            ask(&cache, &reads, due, Freshness::Cached).await
        };
        tokio::select! {
            _ = running => panic!("the running read was never released"),
            value = answered => assert_eq!(value, 1),
        }
        assert_eq!(reads.count(), 1);
    }

    #[tokio::test]
    async fn a_working_copy_nobody_asks_about_is_forgotten() {
        let (cache, reads, t0) = (GitStateCache::default(), Reads::new(), Instant::now());
        ask(&cache, &reads, t0, Freshness::Cached).await;

        let other = WorkingCopy {
            team: TeamId::trusted("team-a".into()).unwrap(),
            node: "n2".into(),
            dir: "/work".into(),
        };
        let later = t0 + FORGET_AFTER;
        cache
            .read(other, later, Freshness::Cached, reads.read())
            .await
            .unwrap();
        assert_eq!(cache.copies.lock().unwrap().len(), 1);
        assert_eq!(ask(&cache, &reads, later, Freshness::Cached).await, 3);
    }
}
