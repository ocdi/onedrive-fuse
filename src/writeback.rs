//! SQLite owns the durable queue. Workers share debounce deadlines and
//! reserve names while uploading, without holding the queue lock over I/O.
use anyhow::Result;
use parking_lot::{Condvar, Mutex};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DELAY: Duration = Duration::from_secs(2);
const WORKERS: usize = 3;
mod saves;
pub(crate) use saves::OfficeLock;

#[derive(Default)]
struct State {
    saves: saves::Saves,
    // Each scheduled path has one deadline and is either in timers or
    // waiting for a specific job. Avoid scanning the queue under the lock
    // shared with foreground fsync, especially during a large tree copy.
    deadlines: HashMap<String, Instant>,
    timers: BTreeSet<(Instant, String)>,
    // Give a foreground recursive delete a short quiet period before the
    // workers compete for durable SQLite commits. Cap the delay per entry.
    delete_idle: Option<Instant>,
    delete_limits: HashMap<String, Instant>,
    // Backoff for explicitly refused uploads only. The journal owns the
    // saved bytes and the locked state across unmounts.
    locks: HashMap<String, Duration>,
    waiting: HashMap<String, Vec<String>>,
    running: HashSet<String>,
    // Keep the worker reservation while notifying the kernel, but release
    // callers that only need the published result.
    notifying: HashSet<String>,
    // A cancelled creation can still have a timer or a reserved worker.
    // Ignore that job until the reused path schedules its own work.
    cancelled: HashSet<String>,
    // One reconnect deadline and at most one in-flight read per mount.
    paused: Option<(Instant, Duration)>,
    disconnected: bool,
    probing: bool,
    backoff: Duration,
    stopping: bool,
}

thread_local! {
    static QUEUE_RETRY: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
}

// Graph's blocking upload stack runs on the caller's thread. Only mounted
// write-back can hand a delay to the queue instead of sleeping inline.
pub(crate) fn with_queue_retry<T>(upload: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            QUEUE_RETRY.set(self.0);
        }
    }
    let _restore = Restore(QUEUE_RETRY.replace(true));
    upload()
}

pub(crate) fn queue_retry() -> bool {
    QUEUE_RETRY.get()
}

impl State {
    fn pause(&mut self, after: Duration) {
        if self.paused.is_none() || self.probing {
            self.backoff =
                (self.backoff * 2).clamp(Duration::from_secs(2), Duration::from_secs(60));
        }
        let now = Instant::now();
        let remaining = self.paused.map_or(Duration::ZERO, |(start, delay)| {
            delay.saturating_sub(now.duration_since(start))
        });
        self.paused = Some((now, remaining.max(after).max(self.backoff)));
    }

    fn schedule_delete(&mut self, path: &str, now: Instant) {
        self.delete_idle = Some(now + Duration::from_millis(500));
        self.delete_limits
            .insert(path.into(), now + Duration::from_secs(30));
        self.schedule(path.into(), now + DELAY);
    }

    fn schedule(&mut self, path: String, when: Instant) {
        self.cancelled.remove(&path);
        self.saves.pending.remove(&path);
        // Saving another revision must not shorten an online lock delay.
        if self.locks.contains_key(&path) && self.deadlines.get(&path).is_some_and(|t| *t >= when) {
            return;
        }
        if let Some(old) = self.deadlines.insert(path.clone(), when)
            && !self.timers.remove(&(old, path.clone()))
        {
            // Already waiting. Completion will use the latest deadline.
            return;
        }
        self.timers.insert((when, path));
    }

    // A remote move needs its destination on the server now. Only advance
    // existing deadlines: never retry a failed or conflicting creation here.
    fn expedite_folder(&mut self, mut path: &str) {
        let now = Instant::now();
        while path != "/" {
            if self.deadlines.get(path).is_some_and(|&when| when > now) {
                self.schedule(path.into(), now);
            }
            path = crate::drive::split(path).0;
        }
    }

    fn take_due(&mut self) -> Option<String> {
        while let Some((when, _)) = self.timers.first() {
            if !self.stopping && *when > Instant::now() {
                break;
            }
            let (when, path) = self.timers.pop_first().unwrap();
            if !self.stopping
                && let (Some(idle), Some(limit)) = (self.delete_idle, self.delete_limits.get(&path))
                && idle.min(*limit) > Instant::now()
            {
                let next = idle.min(*limit);
                self.deadlines.insert(path.clone(), next);
                self.timers.insert((next, path));
                continue;
            }
            let parent = crate::drive::split(&path).0;
            // A second save may arrive while this name is still uploading.
            // A child can also become due before its parent finishes.
            let blocker = if self.running.contains(&path) {
                path.as_str()
            } else if self.running.contains(parent) || self.deadlines.contains_key(parent) {
                parent
            } else {
                self.deadlines.remove(&path);
                self.saves.reserved(&path, when);
                self.delete_limits.remove(&path);
                self.running.insert(path.clone());
                return Some(path);
            };
            self.waiting.entry(blocker.into()).or_default().push(path);
        }
        None
    }

    fn finish(&mut self, path: &str) {
        self.notifying.remove(path);
        self.running.remove(path);
        if !self.deadlines.contains_key(path) {
            self.cancelled.remove(path);
            self.saves.pending.remove(path);
        }
        if let Some(waiters) = self.waiting.remove(path) {
            for waiter in waiters {
                self.timers.insert((self.deadlines[&waiter], waiter));
            }
        }
    }
}

#[derive(Default)]
struct Queue {
    state: Mutex<State>,
    changed: Condvar,
    finished: Condvar,
}

pub(crate) struct Reservation<'a> {
    queue: &'a Queue,
    pub path: String,
    backoff: Option<Duration>,
}

impl Queue {
    fn reconnect(&self, path: &str, after: Duration) {
        let mut state = self.state.lock();
        // A reachable Graph root does not guarantee the transfer host is
        // available. Keep increasing the delay until work succeeds.
        state.pause(after);
        if !state.stopping {
            state.schedule(path.into(), Instant::now());
        }
        self.changed.notify_all();
        self.finished.notify_all();
    }
}

impl Reservation<'_> {
    pub fn delete_restored(&self) {
        self.queue.state.lock().notifying.insert(self.path.clone());
        self.queue.finished.notify_all();
    }

    pub fn newer_save_waiting(&self) -> bool {
        let state = self.queue.state.lock();
        state.cancelled.contains(&self.path)
            // A queued delete can become a replacement after the worker's
            // first check but before it acquires the inode.
            || ((crate::fs::office_lock(&self.path) || state.locks.contains_key(&self.path))
                && state.deadlines.contains_key(&self.path))
            || state.saves.pending.contains_key(&self.path)
                && state
                    .deadlines
                    .get(&self.path)
                    .is_some_and(|when| *when > Instant::now())
    }
    pub fn reconnect(&self, after: Duration) {
        self.queue.reconnect(&self.path, after);
    }

    pub fn namespace_published(&self) {
        let mut state = self.queue.state.lock();
        if state.paused.is_none() {
            state.backoff = Duration::ZERO;
        }
    }

    // A foreground upload may have paused the queue while a worker
    // was waiting for the namespace or the inode.
    pub fn yield_if_paused(&self) -> bool {
        let mut state = self.queue.state.lock();
        if state.cancelled.contains(&self.path) {
            return true;
        }
        if state.paused.is_none() && !state.disconnected {
            return false;
        }
        state.schedule(self.path.clone(), Instant::now());
        true
    }

    // A publication retry may consume the timer for a newer touch.
    // Preserve existing deadlines and never spin while draining on exit.
    pub fn ensure_followup(&self) {
        let mut state = self.queue.state.lock();
        if !state.stopping && !state.deadlines.contains_key(&self.path) {
            state.schedule(self.path.clone(), Instant::now() + DELAY);
            self.queue.changed.notify_one();
        }
    }

    pub fn uploaded(&self, superseded: bool) {
        let mut state = self.queue.state.lock();
        state.saves.uploaded(&self.path);
        state.locks.remove(&self.path);
        // A private revision saved during the request owns its own timer.
        // Otherwise a duplicate timer refers to the just-published bytes.
        if !superseded
            && state.saves.pending.remove(&self.path).is_some()
            && let Some(when) = state.deadlines.remove(&self.path)
            && !state.timers.remove(&(when, self.path.clone()))
            && let Some(waiters) = state.waiting.get_mut(&self.path)
        {
            waiters.retain(|waiter| waiter != &self.path);
        }
        if state.paused.is_none() {
            state.backoff = Duration::ZERO;
        }
    }

    pub fn clear_lock(&self) {
        self.queue.state.lock().locks.remove(&self.path);
    }

    // A foreground unlink can replace a scheduled upload while the worker
    // is waiting to enter the namespace. Let the newer timer run instead.
    pub fn superseded(&self) -> bool {
        self.queue.state.lock().deadlines.contains_key(&self.path)
    }

    /// The last child has finished. This also runs while draining on unmount,
    /// before releasing the worker that can service the parent.
    pub fn wake_parent(&self, parent: &str) {
        self.queue
            .state
            .lock()
            .schedule(parent.into(), Instant::now());
        self.queue.changed.notify_one();
    }

    /// Schedule while the caller still owns the inode, then release the
    /// worker and inode for other work throughout the wait.
    pub fn retry_locked(&self, after: Duration) {
        self.queue.retry_locked(&self.path, self.backoff, after);
    }
}

impl Queue {
    fn retry_locked(&self, path: &str, previous: Option<Duration>, after: Duration) {
        let mut state = self.state.lock();
        if state.stopping {
            return;
        }
        let backoff = previous.map_or(Duration::from_secs(10), |old| {
            (old * 2).min(Duration::from_secs(120))
        });
        let delay = backoff.max(after);
        let Some(when) = Instant::now().checked_add(delay) else {
            event!("upload lock retry delay out of range; edit retained");
            return;
        };
        state.schedule(path.into(), when);
        state.locks.insert(path.into(), backoff);
        self.changed.notify_all();
        event!("write-back locked retry_delay_s={}", delay.as_secs());
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.queue.state.lock().finish(&self.path);
        self.queue.changed.notify_all();
        self.queue.finished.notify_all();
    }
}

impl Queue {
    fn next(&self, probe: &dyn Fn() -> Result<()>) -> Option<Reservation<'_>> {
        let mut state = self.state.lock();
        loop {
            if state.disconnected {
                if state.stopping {
                    return None;
                }
                self.changed.wait(&mut state);
                continue;
            }
            if let Some((start, delay)) = state.paused {
                // Leave unattempted work in SQLite on shutdown. Don't drain
                // an offline queue by sending a request for every name.
                if state.stopping {
                    return None;
                }
                if state.probing {
                    self.changed.wait(&mut state);
                } else if let Some(remaining) = delay.checked_sub(start.elapsed()) {
                    // Bound each sleep, never the server's Retry-After.
                    self.changed
                        .wait_for(&mut state, remaining.min(Duration::from_secs(3600)));
                } else {
                    state.probing = true;
                    crate::activity::RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let result = parking_lot::MutexGuard::unlocked(&mut state, probe);
                    if let Err(e) = result {
                        let after = e
                            .downcast_ref::<crate::drive::RetryAfter>()
                            .map_or(Duration::ZERO, |r| r.0);
                        state.pause(after);
                        event!("write-back reconnect deferred");
                    } else if state.paused == Some((start, delay)) && !state.stopping {
                        state.paused = None;
                        event!("write-back connection restored");
                    }
                    state.probing = false;
                    self.changed.notify_all();
                }
                continue;
            }
            if let Some(path) = state.take_due() {
                // A replacement can commit between reservation and inode
                // acquisition. Keep retry history through any handoff.
                let backoff = state.locks.get(&path).copied();
                if backoff.is_some() {
                    // Don't force a retry during shutdown or wait for a lock
                    // held by another client. The next mount resumes it.
                    if state.stopping {
                        state.finish(&path);
                        continue;
                    }
                    crate::activity::RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                return Some(Reservation {
                    queue: self,
                    path,
                    backoff,
                });
            }
            match state.timers.first() {
                Some(&(until, _)) => {
                    self.changed.wait_until(&mut state, until);
                }
                None if state.stopping && state.deadlines.is_empty() => return None,
                None => self.changed.wait(&mut state),
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct WriteBack {
    queue: Arc<Queue>,
    workers: Vec<JoinHandle<()>>,
}

impl WriteBack {
    pub fn monitor(&self, link: &crate::drive::Connectivity) {
        let queue = Arc::downgrade(&self.queue);
        link.subscribe(move |down| {
            if let Some(queue) = queue.upgrade() {
                let mut state = queue.state.lock();
                state.disconnected = down;
                if !down
                    && !state.probing
                    && state
                        .paused
                        .is_some_and(|(start, delay)| start.elapsed() >= delay)
                {
                    state.paused = None;
                }
                queue.changed.notify_all();
                queue.finished.notify_all();
            }
        });
    }

    pub fn reconnect(&self, path: &str, after: Duration) {
        self.queue.reconnect(path, after);
    }

    #[cfg(test)]
    pub fn expire_pause(&self) {
        self.queue.state.lock().paused.as_mut().unwrap().1 = Duration::ZERO;
    }
    #[cfg(test)]
    pub fn last_backoff(&self) -> Duration {
        self.queue.state.lock().backoff
    }
    #[cfg(test)]
    pub fn pause_delay(&self) -> Option<Duration> {
        self.queue.state.lock().paused.map(|(_, delay)| delay)
    }
    #[cfg(test)]
    pub fn wait_for_reconnect(&self) {
        let until = Instant::now() + Duration::from_secs(5);
        let mut state = self.queue.state.lock();
        while state.paused.is_some() || state.disconnected {
            assert!(!self.queue.changed.wait_until(&mut state, until).timed_out());
        }
    }
    pub fn reconnecting(&self) -> bool {
        let state = self.queue.state.lock();
        state.disconnected || state.paused.is_some()
    }

    pub fn reporter(&self) -> impl Fn() -> bool + Send + use<> {
        let queue = self.queue.clone();
        move || {
            let state = queue.state.lock();
            state.disconnected || state.paused.is_some()
        }
    }

    pub fn waiting_on_lock(&self, path: &str) -> bool {
        self.queue.state.lock().locks.contains_key(path)
    }

    pub(crate) fn foreground_locked(&self, path: &str, after: Duration) {
        self.queue.retry_locked(path, None, after);
    }

    #[cfg(test)]
    pub(crate) fn deadline(&self, path: &str) -> Instant {
        self.queue.state.lock().deadlines[path]
    }

    pub fn start(
        probe: impl Fn() -> Result<()> + Send + Sync + 'static,
        upload: impl Fn(&Reservation<'_>) -> Result<()> + Send + Sync + 'static,
    ) -> Result<Self> {
        let mut pool = Self::default();
        let upload = Arc::new(upload);
        let probe = Arc::new(probe);
        for i in 0..WORKERS {
            let probe = probe.clone();
            let queue = pool.queue.clone();
            let upload = upload.clone();
            let worker = thread::Builder::new().name(format!("onedrive-up-{i}")).spawn(move || {
                while let Some(job) = queue.next(&*probe) {
                    if let Err(e) = upload(&job) {
                        let path = &job.path;
                        event!("write-back failed; check status");
                        eprintln!("Background sync failed for {path:?}: {e:#}. Check status before continuing.");
                    }
                }
            })?;
            pool.workers.push(worker);
        }
        Ok(pool)
    }

    pub fn schedule(&self, path: &str) {
        if self.workers.is_empty() {
            // An offline mount only needs the durable journal.
            return;
        }
        self.queue
            .state
            .lock()
            .schedule(path.into(), Instant::now() + DELAY);
        self.queue.changed.notify_one();
    }

    pub fn running(&self, path: &str) -> bool {
        self.queue.state.lock().running.contains(path)
    }

    pub fn schedule_move(&self, path: &str) {
        let mut state = self.queue.state.lock();
        state.expedite_folder(crate::drive::split(path).0);
        state.schedule(path.into(), Instant::now());
        self.queue.changed.notify_all();
    }

    pub fn schedule_delete(&self, path: &str) {
        if !self.workers.is_empty() {
            self.queue
                .state
                .lock()
                .schedule_delete(path, Instant::now());
            self.queue.changed.notify_one();
        }
    }

    /// A creation was cancelled, renamed or published in the foreground.
    /// A new item at its old name starts with its own timer.
    pub fn forget_lock(&self, path: &str) {
        let mut state = self.queue.state.lock();
        state.locks.remove(path);
        state.saves.pending.remove(path);
        if state.deadlines.contains_key(path) || state.running.contains(path) {
            state.cancelled.insert(path.into());
        }
    }

    pub fn rescheduler(&self) -> impl Fn(&str) + Send + 'static + use<> {
        let queue = self.queue.clone();
        move |path| {
            queue.state.lock().schedule(path.into(), Instant::now());
            queue.changed.notify_one();
        }
    }

    pub fn wait_for_publication(&self, path: &str) {
        let until = Instant::now() + Duration::from_secs(30);
        let mut state = self.queue.state.lock();
        while state.running.contains(path) && !state.notifying.contains(path) {
            if self
                .queue
                .finished
                .wait_until(&mut state, until)
                .timed_out()
            {
                break;
            }
        }
    }

    // The server can acknowledge a timestamp before its version is
    // published locally. Advance a queued publication retry once, then
    // wait only while the reader's version still needs publication.
    pub fn wait_for_timestamp_publication(
        &self,
        path: &str,
        still_pending: impl Fn() -> bool,
    ) -> bool {
        let until = Instant::now() + Duration::from_secs(30);
        let mut state = self.queue.state.lock();
        let mut advanced = false;
        while still_pending() {
            if state.stopping || state.disconnected || state.paused.is_some() {
                break;
            }
            if !state.running.contains(path) {
                let Some(&when) = state.deadlines.get(path) else {
                    break;
                };
                if !advanced {
                    if when > Instant::now() {
                        state.schedule(path.into(), Instant::now());
                        self.queue.changed.notify_one();
                    }
                    advanced = true;
                }
            }
            if self
                .queue
                .finished
                .wait_until(&mut state, until)
                .timed_out()
            {
                break;
            }
        }
        !still_pending()
    }

    // Called without namespace or inode locks so a worker can publish the
    // folder. The caller rechecks the journal on completion or timeout.
    pub fn wait_for_folder(&self, path: &str) {
        let until = Instant::now() + Duration::from_secs(30);
        let queue = &self.queue;
        let mut state = queue.state.lock();
        state.expedite_folder(path);
        queue.changed.notify_all();
        while state.paused.is_none()
            && !state.disconnected
            && (state.running.contains(path) || state.deadlines.contains_key(path))
        {
            if queue.finished.wait_until(&mut state, until).timed_out() {
                event!("rename timed out waiting for destination folder");
                break;
            }
        }
    }
}

impl Drop for WriteBack {
    fn drop(&mut self) {
        self.queue.state.lock().stopping = true;
        self.queue.changed.notify_all();
        for worker in self.workers.drain(..) {
            if worker.join().is_err() {
                eprintln!("Background uploader stopped unexpectedly. Check status.");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn reserved_work_yields_after_namespace_wait() {
        let queue = Queue::default();
        let namespace = parking_lot::RwLock::new(());
        let guard = namespace.write();
        let (tx, rx) = mpsc::channel();
        queue
            .state
            .lock()
            .schedule("/folder".into(), Instant::now());
        thread::scope(|scope| {
            scope.spawn(|| {
                let job = queue.next(&|| unreachable!()).unwrap();
                tx.send(()).unwrap();
                let _names = namespace.read();
                assert!(job.yield_if_paused());
            });
            rx.recv_timeout(Duration::from_secs(3)).unwrap();
            queue.reconnect("/file", Duration::from_secs(120));
            drop(guard);
        });
        assert!(queue.state.lock().deadlines.contains_key("/folder"));
    }

    #[test]
    fn reconnect_probe_runs_without_queue_lock_and_cannot_erase_new_pause() {
        let queue = Queue::default();
        {
            let mut state = queue.state.lock();
            state.schedule("/file".into(), Instant::now());
            state.paused = Some((Instant::now(), Duration::ZERO));
        }
        let job = queue.next(&|| {
            let mut state = queue.state.try_lock().expect("probe held queue lock");
            assert!(state.probing);
            // Another in-flight request has received a throttle while this
            // probe was outstanding. Shutdown must retain all unsent work.
            state.pause(Duration::from_secs(120));
            state.stopping = true;
            Ok(())
        });
        assert!(job.is_none());
        let state = queue.state.lock();
        assert!(!state.probing);
        assert!(state.paused.unwrap().1 >= Duration::from_secs(120));
        assert!(state.deadlines.contains_key("/file"));
    }

    #[test]
    fn namespace_success_resets_backoff_without_clearing_concurrent_pause() {
        let queue = Queue::default();
        queue.state.lock().schedule("/dir".into(), Instant::now());
        let job = queue.next(&|| unreachable!()).unwrap();
        for _ in 0..3 {
            queue.state.lock().pause(Duration::ZERO);
            assert_eq!(queue.state.lock().backoff, Duration::from_secs(2));
            queue.state.lock().paused = None;
            job.namespace_published();
        }
        queue.state.lock().pause(Duration::from_secs(90));
        job.namespace_published();
        assert_eq!(
            queue.state.lock().paused.unwrap().1,
            Duration::from_secs(90)
        );
    }

    #[test]
    fn reconnect_backoff_preserves_server_delay_and_stops_without_drain() {
        let queue = Queue::default();
        let mut state = queue.state.lock();
        state.schedule("/file".into(), Instant::now());
        drop(state);
        let job = queue.next(&|| unreachable!()).unwrap();
        let now = Instant::now();
        job.reconnect(Duration::from_secs(120));
        drop(job);
        let mut state = queue.state.lock();
        state.pause(Duration::ZERO);
        let (start, delay) = state.paused.unwrap();
        assert!(start + delay >= now + Duration::from_secs(120));
        state.probing = true;
        for seconds in [4, 8, 16, 32, 60, 60] {
            state.pause(Duration::ZERO);
            assert_eq!(state.backoff, Duration::from_secs(seconds));
        }
        state.stopping = true;
        drop(state);
        assert!(queue.next(&|| unreachable!()).is_none());
    }

    #[test]
    fn delete_bursts_yield_to_foreground_without_starving_uploads_or_shutdown() {
        let mut state = State::default();
        let now = Instant::now();
        state.schedule_delete("/old", now - Duration::from_secs(31));
        state.schedule_delete("/recent", now - DELAY);
        state.schedule_delete("/last", now);
        state.schedule("/upload".into(), now);
        assert_eq!(state.take_due().as_deref(), Some("/old"));
        assert_eq!(state.take_due().as_deref(), Some("/upload"));
        assert!(state.take_due().is_none());
        state.stopping = true;
        assert_eq!(state.take_due().as_deref(), Some("/recent"));
        assert_eq!(state.take_due().as_deref(), Some("/last"));
        assert!(state.delete_limits.is_empty());
    }

    #[test]
    fn restored_delete_releases_create_before_kernel_invalidation() {
        let uploads = WriteBack::default();
        let path = "/.~lock.sheet.xlsx#";
        uploads
            .queue
            .state
            .lock()
            .schedule(path.into(), Instant::now());
        let job = uploads.queue.next(&|| unreachable!()).unwrap();
        job.delete_restored();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                uploads.wait_for_publication(path);
                tx.send(()).unwrap();
            });
            let published = rx.recv_timeout(Duration::from_secs(2));
            drop(job);
            published.unwrap();
        });
        assert!(uploads.queue.state.lock().notifying.is_empty());
    }

    #[test]
    fn old_upload_reservation_yields_to_recreated_lock_timer() {
        let queue = Queue::default();
        let path = "/.~lock.sheet.xlsx#";
        queue.state.lock().schedule(path.into(), Instant::now());
        let upload = queue.next(&|| Ok(())).unwrap();
        assert!(!upload.superseded());
        let later = Instant::now() + DELAY;
        queue.state.lock().schedule(path.into(), later);
        assert!(upload.superseded());
        assert!(upload.newer_save_waiting());
        drop(upload);
        let mut state = queue.state.lock();
        assert_eq!(state.deadlines[path], later);
        assert!(state.take_due().is_none());
    }

    #[test]
    fn lock_waits_back_off_without_blocking_siblings_or_shutdown() {
        let queue = Queue::default();
        let path = "/sheet";
        queue.state.lock().schedule(path.into(), Instant::now());
        let mut job = queue.next(&|| Ok(())).unwrap();
        for seconds in [10, 20, 40, 80, 120, 120] {
            let start = Instant::now();
            job.retry_locked(Duration::ZERO);
            drop(job);
            let mut state = queue.state.lock();
            let when = state.deadlines[path];
            assert!(when >= start + Duration::from_secs(seconds));
            assert_eq!(state.locks[path], Duration::from_secs(seconds));
            state.schedule(path.into(), Instant::now() + DELAY);
            assert_eq!(state.deadlines[path], when);
            state.schedule("/other".into(), Instant::now());
            assert_eq!(state.take_due().as_deref(), Some("/other"));
            state.finish("/other");
            assert!(state.take_due().is_none());
            // Advance the timer without a real wait.
            state.timers.remove(&(when, path.into()));
            let now = Instant::now();
            state.deadlines.insert(path.into(), now);
            state.timers.insert((now, path.into()));
            drop(state);
            job = queue.next(&|| Ok(())).unwrap();
        }
        let start = Instant::now();
        job.retry_locked(Duration::from_secs(300));
        drop(job);
        let deadline = queue.state.lock().deadlines[path];
        assert!(deadline >= start + Duration::from_secs(300));
        // A replacement lock unlink and recreation both schedule the same ID.
        for _ in 0..2 {
            queue
                .state
                .lock()
                .schedule(path.into(), Instant::now() + DELAY);
            assert_eq!(queue.state.lock().deadlines[path], deadline);
        }
        queue.state.lock().stopping = true;
        assert!(queue.next(&|| Ok(())).is_none());
    }

    #[test]
    fn a_move_expedites_only_scheduled_destination_ancestors() {
        let mut state = State::default();
        let later = Instant::now() + Duration::from_secs(60);
        for path in ["/a", "/a/b", "/a/b/file", "/other"] {
            state.schedule(path.into(), later);
        }
        state.expedite_folder("/a/b");
        state.expedite_folder("/conflict");
        assert_eq!(state.take_due().as_deref(), Some("/a"));
        assert!(state.take_due().is_none());
        state.finish("/a");
        assert_eq!(state.take_due().as_deref(), Some("/a/b"));
        state.finish("/a/b");
        assert!(state.take_due().is_none());
        assert_eq!(state.deadlines.len(), 2);
    }

    #[test]
    fn a_busy_parent_only_blocks_its_branch_and_keeps_the_latest_save() {
        let mut state = State::default();
        let now = Instant::now();
        for path in ["/a", "/a/b", "/a/b/c", "/z"] {
            state.schedule(path.into(), now);
        }
        assert_eq!(state.take_due().as_deref(), Some("/a"));
        assert_eq!(state.take_due().as_deref(), Some("/z"));
        assert!(state.take_due().is_none());
        state.schedule("/a/b/c".into(), now + Duration::from_secs(60));
        state.finish("/a");
        assert_eq!(state.take_due().as_deref(), Some("/a/b"));
        state.finish("/a/b");
        assert!(state.take_due().is_none());
        // Shutdown skips the delay, while preserving same-name exclusion.
        state.stopping = true;
        state.schedule("/z".into(), now);
        assert_eq!(state.take_due().as_deref(), Some("/a/b/c"));
        assert!(state.take_due().is_none());
        state.finish("/z");
        assert_eq!(state.take_due().as_deref(), Some("/z"));
        assert!(state.deadlines.is_empty() && state.waiting.is_empty());
    }

    #[test]
    fn unrelated_uploads_overlap_and_shutdown_drains_once_per_name() -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let pool = WriteBack::start(
            || Ok(()),
            move |job| {
                tx.send(job.path.clone())?;
                wait.lock().recv_timeout(Duration::from_secs(5))?;
                Ok(())
            },
        )?;
        for path in ["/a", "/b", "/a"] {
            pool.schedule(path);
        }
        let drain = thread::spawn(move || drop(pool));
        let first = rx.recv_timeout(Duration::from_secs(3))?;
        let second = rx.recv_timeout(Duration::from_secs(3))?;
        assert_ne!(first, second);
        release.send(())?;
        release.send(())?;
        drain.join().unwrap();
        assert!(rx.try_recv().is_err());
        Ok(())
    }
}
