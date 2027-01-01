//! One low-priority listing at a time. Repeated getattr calls on the same
//! folder must neither queue duplicate pages nor wait behind a Graph call.
use super::{
    Mount, Node,
    actions::{Actions, Fetch},
};
use crate::drive::{Listing, RetryAfter, Shortcuts};
use anyhow::Result;
use parking_lot::{Condvar, Mutex};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Warm,
    Ahead,
    Delta,
    Browse,
}

pub(super) const CAPACITY: usize = 128;

struct Job {
    retry: RefreshRetry,
    warm: bool,
    after_unlink: bool,
    priority: Priority,
    node: Arc<Node>,
    generation: u64,
    queued: Instant,
}

// A link can recover between the failed read and the worker handling it.
// Allow one retry per job across reconnects: a successful root probe does
// not guarantee that the same directory can be listed.
#[derive(Default)]
pub(super) struct RefreshRetry {
    retried: bool,
}

impl RefreshRetry {
    pub(super) fn retain(&mut self, err: &anyhow::Error) -> bool {
        if self.retried || !crate::drive::interrupted(err) || err.is::<RetryAfter>() {
            return false;
        }
        self.retried = true;
        true
    }
}

impl Job {
    fn update(&mut self, node: &Arc<Node>, generation: u64, priority: Priority, queued: Instant) {
        let changed = generation != self.generation || !Arc::ptr_eq(node, &self.node);
        if changed {
            self.after_unlink = false;
            self.retry = RefreshRetry::default();
        }
        // A listing obtained before invalidation or promotion cannot
        // satisfy the newer request. Plain duplicates keep their cutoff.
        if changed || priority > self.priority {
            self.queued = queued;
        }
        self.generation = generation;
        self.node = node.clone();
        self.priority = self.priority.max(priority);
    }
}

#[derive(Default)]
struct State {
    pending: VecDeque<Job>,
    // The single active job can need a new generation while pending is full.
    rerun: Option<Job>,
    active: Option<(fuser::INodeNo, u64, Priority)>,
    active_warm: bool,
    retry: HashMap<fuser::INodeNo, Instant>,
    paused: Option<Instant>,
    speculative_pause: Option<Instant>,
    speculative_after: Option<Instant>,
    foreground: usize,
    superseded: bool,
    attempted: bool,
    cancelled: bool,
    uploads: Option<Weak<super::WriteBack>>,
    disconnected: bool,
    joins: u64,
}

impl State {
    fn retain_interrupted(&mut self, mut job: Job, priority: Priority) {
        if self.cancelled
            || self.superseded
            || self.rerun.is_some()
            || job.node.invalidations.load(Ordering::Relaxed) != job.generation
            || self
                .pending
                .iter()
                .any(|other| other.node.ino == job.node.ino)
        {
            return;
        }
        job.priority = priority;
        if self.pending.len() == CAPACITY {
            self.rerun = Some(job);
        } else {
            let i = self
                .pending
                .partition_point(|other| other.priority > priority);
            self.pending.insert(i, job);
        }
    }

    fn reconnecting(&self) -> bool {
        self.uploads
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|u| u.reconnecting())
    }

    fn backoff(&mut self, err: &anyhow::Error, now: Instant, speculative: bool) {
        if let Some(delay) = err.downcast_ref::<crate::drive::ListingBackoff>() {
            if speculative {
                self.speculative_pause = now.checked_add(delay.0);
            } else {
                self.paused = now.checked_add(delay.0);
            }
        } else if let Some(delay) = err.downcast_ref::<RetryAfter>() {
            // Graph provides no narrower resource scope for these deadlines.
            self.paused = now.checked_add(delay.0);
        }
    }
}

// The original folder ID must follow the result even when a foreground
// reader takes responsibility for publishing the listing.
type Page = (Listing, Shortcuts, Option<String>);

struct Flight {
    node: Arc<Node>,
    generation: u64,
    receiver: mpsc::Receiver<Result<Page>>,
}

#[derive(Default)]
pub(super) struct Queue {
    state: Mutex<State>,
    ready: Condvar,
    stop: AtomicBool,
    flight: Mutex<Option<Flight>>,
}

pub(super) struct Foreground<'a>(&'a Queue);

impl Drop for Foreground<'_> {
    fn drop(&mut self) {
        self.0.state.lock().foreground -= 1;
        self.0.ready.notify_one();
    }
}

impl Queue {
    pub(super) fn report(&self) -> String {
        let state = self.state.lock();
        format!(
            "Directory listings: {} queued, {} active, foreground joins: {}\n",
            state.pending.len() + usize::from(state.rerun.is_some()),
            usize::from(state.active.is_some()),
            state.joins
        )
    }

    pub(super) fn warm(&self, mount: &Mount) {
        self.state.lock().uploads = mount.uploads.as_ref().map(Arc::downgrade);
        let root = mount.index.lock().nodes[0].clone();
        self.enqueue(&root, Priority::Warm);
    }

    // Coalesce bursts of sibling counts. Only a real readdir or the initial
    // root job can expand the frontier; speculative children never do.
    pub(super) fn ahead(&self, children: Vec<Arc<Node>>, root: bool) {
        let mut state = self.state.lock();
        if let Some((ino, _, priority)) = state.active {
            state.superseded = (priority == Priority::Ahead
                || (priority == Priority::Warm && !children.is_empty()))
                && !(root && ino == fuser::INodeNo(1))
                && !children.iter().any(|child| child.ino == ino);
        }
        state.pending.retain_mut(|j| {
            if j.priority != Priority::Ahead {
                return true;
            }
            j.priority = Priority::Warm;
            j.warm
        });
        state.speculative_after = Some(Instant::now() + Duration::from_millis(150));
        for child in children {
            self.insert(&mut state, &child, Priority::Ahead, root);
        }
    }

    pub(super) fn foreground(&self) -> Foreground<'_> {
        self.state.lock().foreground += 1;
        Foreground(self)
    }

    pub(super) fn allow_page(&self, node: &Node, generation: u64) -> bool {
        if self.stop.load(Ordering::Acquire)
            || node.invalidations.load(Ordering::Relaxed) != generation
        {
            return false;
        }
        // A reader that joined this listing now needs it in the foreground.
        if self.flight.lock().is_none() {
            return !self.state.lock().cancelled;
        }
        let state = self.state.lock();
        if state.active == Some((node.ino, generation, Priority::Browse)) {
            return !state.cancelled;
        }
        state
            .pending
            .front()
            .is_none_or(|j| j.priority < Priority::Delta)
            && state.foreground == 0
            && !state.superseded
            && !state.reconnecting()
    }

    // Register under the listing lock. Hand off before reacquiring any
    // filesystem lock: a cold reader may already hold both locks.
    pub(super) fn begin(&self, node: &Arc<Node>, generation: u64) -> mpsc::Sender<Result<Page>> {
        self.state.lock().attempted = true;
        let (sender, receiver) = mpsc::channel();
        *self.flight.lock() = Some(Flight {
            node: node.clone(),
            generation,
            receiver,
        });
        sender
    }

    // Explicit probes own the listing lock here. Retire a speculative
    // response so it cannot win publication during the newer request.
    pub(super) fn supersede(&self, node: &Arc<Node>) {
        if self
            .flight
            .lock()
            .take_if(|f| Arc::ptr_eq(&f.node, node))
            .is_some()
        {
            self.state.lock().cancelled = true;
        }
    }

    pub(super) fn join(&self, node: &Arc<Node>) -> Option<Result<Page>> {
        self.receive(node, true)
    }

    pub(super) fn collect(&self, node: &Arc<Node>) -> Option<Result<Page>> {
        self.receive(node, false)
    }

    fn receive(&self, node: &Arc<Node>, foreground: bool) -> Option<Result<Page>> {
        let flight = self.flight.lock().take_if(|f| {
            Arc::ptr_eq(&f.node, node) && f.generation == node.invalidations.load(Ordering::Relaxed)
        })?;
        if foreground {
            self.state.lock().joins += 1;
        }
        let result = flight.receiver.recv().ok();
        if node.invalidations.load(Ordering::Relaxed) != flight.generation {
            return Some(Err(crate::drive::error(libc::ESTALE)));
        }
        result
    }

    // Called under the namespace write lock. A cold request has no SQLite
    // row to expire yet. Readers taking a flight hold a namespace read lock.
    pub(super) fn reset_flight(&self) {
        let flight = self.flight.lock().take();
        if let Some(flight) = flight {
            flight.node.invalidations.fetch_add(1, Ordering::Relaxed);
            let mut state = self.state.lock();
            let warm = state.active_warm && !state.superseded;
            if let Some(job) = state
                .pending
                .iter_mut()
                .find(|job| Arc::ptr_eq(&job.node, &flight.node) && job.priority >= Priority::Delta)
            {
                job.update(
                    &flight.node,
                    flight.node.invalidations.load(Ordering::Relaxed),
                    job.priority,
                    Instant::now(),
                );
                job.warm |= warm;
            } else if !state.superseded
                && let Some((_, _, priority)) = state.active
            {
                self.insert(&mut state, &flight.node, priority, warm);
            }
        }
    }

    // Speculation is not browse demand. Promoting it to a delta refresh
    // would bypass verification of the parent after a remount.
    pub(super) fn refresh_requested(&self, node: &Node) -> bool {
        let state = self.state.lock();
        state
            .active
            .is_some_and(|(ino, _, p)| ino == node.ino && p >= Priority::Delta)
            || state
                .pending
                .iter()
                .chain(&state.rerun)
                .any(|j| j.node.ino == node.ino && j.priority >= Priority::Delta)
    }

    pub(super) fn schedule(&self, node: &Arc<Node>) {
        self.enqueue(node, Priority::Delta);
    }

    // Serialize the generation change with dequeue and worker completion.
    // A confirmed member update does not satisfy a requested full refresh.
    pub(super) fn member_changed(&self, node: &Arc<Node>) -> u64 {
        self.change_member(node, false)
    }

    pub(super) fn after_unlink(&self, parent: &Arc<Node>) {
        self.change_member(parent, true);
    }

    fn change_member(&self, node: &Arc<Node>, after_unlink: bool) -> u64 {
        let mut state = self.state.lock();
        let old = node.invalidations.fetch_add(1, Ordering::Relaxed);
        let active = state
            .active
            .filter(|(ino, _, _)| *ino == node.ino)
            .map(|(_, _, p)| p);
        let pending = state
            .pending
            .iter()
            .chain(&state.rerun)
            .find(|j| Arc::ptr_eq(&j.node, node))
            .map(|j| j.priority);
        if let Some(priority) = active.max(pending).filter(|p| *p >= Priority::Delta) {
            self.insert(&mut state, node, priority, false);
            // Unlink invalidates the disk snapshot too. Only the requested
            // refresh for this generation may rebuild that unusable row.
            let State { pending, rerun, .. } = &mut *state;
            if after_unlink
                && let Some(job) = pending
                    .iter_mut()
                    .chain(rerun)
                    .find(|j| Arc::ptr_eq(&j.node, node))
            {
                job.after_unlink = true;
            }
        }
        old
    }

    pub(super) fn browsed(&self, node: &Arc<Node>) {
        self.enqueue(node, Priority::Browse);
    }

    fn enqueue(&self, node: &Arc<Node>, priority: Priority) {
        self.insert(
            &mut self.state.lock(),
            node,
            priority,
            priority == Priority::Warm,
        );
    }

    fn insert(&self, state: &mut State, node: &Arc<Node>, priority: Priority, warm: bool) {
        let generation = node.invalidations.load(Ordering::Relaxed);
        // A root verification already fetches the full listing. Promote it
        // in place so the next page doesn't yield to a second copy of itself.
        if priority == Priority::Browse
            && node.ino == fuser::INodeNo(1)
            && state.active == Some((node.ino, generation, Priority::Warm))
            && !state.cancelled
        {
            state.active = Some((node.ino, generation, Priority::Browse));
            return;
        }
        let warm = warm || state.active == Some((node.ino, generation, Priority::Warm));
        let queued = Instant::now();
        if let Some(job) = state.rerun.as_mut().filter(|j| j.node.ino == node.ino) {
            job.update(node, generation, priority, queued);
            job.warm |= warm;
            return;
        }
        state.retry.retain(|_, due| *due > queued);
        if state.active.is_some_and(|(ino, version, active)| {
            ino == node.ino
                && version == generation
                && (active >= Priority::Delta || priority < Priority::Delta)
        }) || state.retry.contains_key(&node.ino)
        {
            return;
        }
        let pending = &mut state.pending;
        let job = if let Some(i) = pending.iter().position(|j| j.node.ino == node.ino) {
            let job = &mut pending[i];
            job.warm |= warm;
            let promoted = priority > job.priority;
            job.update(node, generation, priority, queued);
            if !promoted {
                return;
            }
            pending.remove(i).unwrap()
        } else {
            Job {
                retry: RefreshRetry::default(),
                warm,
                after_unlink: false,
                priority,
                node: node.clone(),
                generation,
                queued,
            }
        };
        // FIFO within a priority. A full queue may displace only lower-priority work.
        let i = pending.partition_point(|other| other.priority >= priority);
        if i < CAPACITY {
            if pending.len() == CAPACITY {
                pending.pop_back();
            }
            pending.insert(i, job);
            self.ready.notify_one();
        } else if priority >= Priority::Delta
            && state.active.is_some_and(|(ino, version, p)| {
                ino == node.ino && version != generation && p >= Priority::Delta
            })
        {
            state.rerun = Some(job);
        }
    }

    fn next(&self) -> Option<Job> {
        let mut state = self.state.lock();
        while !self.stop.load(Ordering::Acquire) {
            if state.disconnected {
                self.ready.wait(&mut state);
                continue;
            }
            if let Some(due) = state.paused
                && due > Instant::now()
            {
                self.ready.wait_until(&mut state, due);
            } else if let Some(front) = state.pending.front() {
                if front.priority < Priority::Delta {
                    if state.foreground > 0 {
                        self.ready.wait(&mut state);
                        continue;
                    }
                    if let Some(due) = state.speculative_after.max(state.speculative_pause)
                        && due > Instant::now()
                    {
                        self.ready.wait_until(&mut state, due);
                        continue;
                    }
                    if state.reconnecting() {
                        self.ready.wait_for(&mut state, Duration::from_secs(1));
                        continue;
                    }
                }
                // Reuse the slot freed by dequeue, preserving FIFO among
                // equals. A promoted rerun can itself be the next job.
                let job = if state
                    .rerun
                    .as_ref()
                    .is_some_and(|j| j.priority > front.priority)
                {
                    state.rerun.take().unwrap()
                } else {
                    let job = state.pending.pop_front().unwrap();
                    if let Some(retry) = state.rerun.take() {
                        let i = state
                            .pending
                            .partition_point(|j| j.priority >= retry.priority);
                        state.pending.insert(i, retry);
                    }
                    job
                };
                state.superseded = false;
                state.attempted = false;
                state.cancelled = false;
                state.active = Some((job.node.ino, job.generation, job.priority));
                state.active_warm = job.warm;
                return Some(job);
            } else {
                self.ready.wait(&mut state);
            }
        }
        None
    }
}

pub(super) struct Refresh {
    pub queue: Arc<Queue>,
    worker: Option<JoinHandle<()>>,
}

impl Refresh {
    pub fn start(mount: &Mount) -> Result<Self> {
        let actions = Actions::new(mount);
        let root = mount.cache.root().to_owned();
        let index = mount.index.clone();
        let queue = Arc::new(Queue::default());
        if let Some(link) = mount.drive.connectivity() {
            let target = Arc::downgrade(&queue);
            link.subscribe(move |down| {
                if let Some(queue) = target.upgrade() {
                    queue.state.lock().disconnected = down;
                    queue.ready.notify_all();
                }
            });
        }
        let jobs = queue.clone();
        let worker = thread::Builder::new()
            .name("onedrive-list".into())
            .spawn(move || {
                while let Some(mut job) = jobs.next() {
                    let speculative = job.priority < Priority::Delta;
                    let source = if speculative {
                        Fetch::Prefetch(&job.node, job.generation, &jobs)
                    } else if job.after_unlink {
                        Fetch::AfterUnlink(&job.node, job.generation)
                    } else {
                        Fetch::Background(&job.node, job.generation)
                    };
                    let result = actions.fetch(&job.node.path, job.queued, &jobs.stop, source);
                    jobs.flight.lock().take();
                    if job.warm
                        && job.node.path == root
                        && let Ok(items) = &result
                        && job.generation == job.node.invalidations.load(Ordering::Relaxed)
                    {
                        for (name, _) in items.iter().filter(|(_, item)| item.folder).take(CAPACITY)
                        {
                            let path = format!("{}/{name}", root.trim_end_matches('/'));
                            let child = index.lock().register(path);
                            jobs.enqueue(&child, Priority::Warm);
                        }
                    }
                    let mut state = jobs.state.lock();
                    let active = state.active.take().map(|(_, _, p)| p);
                    let still_speculative = active.is_some_and(|p| p < Priority::Delta);
                    if jobs.stop.load(Ordering::Acquire) {
                        progress!("Background directory refresh stopped.");
                        break;
                    }
                    // Give the first foreground lookup time to request an
                    // expired root refresh before starting cold siblings.
                    if (job.warm && job.node.path == root)
                        || (speculative
                            && (state.attempted
                                || result
                                    .as_ref()
                                    .is_err_and(|e| e.is::<super::actions::ListingBusy>())))
                    {
                        let delay = if job.priority == Priority::Warm {
                            Duration::from_secs(1)
                        } else {
                            Duration::from_millis(100)
                        };
                        state.speculative_after = Some(Instant::now() + delay);
                    }
                    state.retry.remove(&job.node.ino);
                    if let Err(err) = result {
                        if speculative
                            && job.node.path == root
                            && err.is::<super::actions::ListingBusy>()
                        {
                            jobs.insert(&mut state, &job.node, Priority::Warm, true);
                        }
                        let now = Instant::now();
                        state.backoff(&err, now, still_speculative);
                        if job.retry.retain(&err)
                            && let Some(priority) = active
                        {
                            state.retain_interrupted(job, priority);
                            continue;
                        }
                        if !speculative
                            && job.node.invalidations.load(Ordering::Relaxed) == job.generation
                        {
                            state
                                .retry
                                .insert(job.node.ino, now + Duration::from_secs(5));
                        }
                        event!("directory background refresh deferred");
                    }
                }
            })?;
        Ok(Self {
            queue,
            worker: Some(worker),
        })
    }

    pub(super) fn stop(&self) {
        let state = self.queue.state.lock();
        if !self.queue.stop.swap(true, Ordering::AcqRel) && state.active.is_some() {
            progress!(
                "Stopping an active background directory refresh. Waiting for the current request to finish."
            );
        }
        self.queue.ready.notify_one();
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        self.stop();
        if self.worker.take().unwrap().join().is_err() {
            event!("directory refresh worker stopped unexpectedly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cache::Cache, drive::Local, fs::Index};

    #[test]
    fn queued_mtime_reuses_browsable_versions_but_rechecks_invalidated_listings() -> Result<()> {
        use std::time::SystemTime;
        for checked in [-1, -2] {
            let tmp = tempfile::tempdir()?;
            let remote = tmp.path().join("remote");
            std::fs::create_dir(&remote)?;
            let path = remote.join("note");
            std::fs::write(&path, b"old")?;
            let mut mount = Mount::new(
                Box::new(Local(remote.clone())),
                Cache::open(&tmp.path().join("cache"), 0)?,
                true,
                Duration::from_secs(60),
            )?;
            // Hold both queues so the foreground result is deterministic.
            mount.uploads = Some(Arc::default());
            let refresh = Refresh::start(&mount)?;
            refresh.queue.state.lock().paused = Some(Instant::now() + Duration::from_secs(60));
            mount.refresh = Some(refresh);
            let original = mount.drive.list("/")?;
            mount.cache.store_directory("/", &original)?;
            mount
                .cache
                .db
                .lock()
                .execute("UPDATE directories SET checked=? WHERE path='/'", [checked])?;
            std::fs::rename(&path, remote.join("previous"))?;
            std::fs::write(&path, b"replacement")?;
            let replacement = Local::item(&path)?;
            let node = mount.index.lock().register("/note".into());
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(123);
            let attr = mount.set_modified(&node, time)?.unwrap();
            assert_eq!(attr.mtime, time);
            let job = mount.cache.queued_time("/note")?.unwrap();
            if checked == -1 {
                assert_eq!(attr.size, 3);
                assert_eq!(Some(job.version), original["note"].version);
                assert!(mount.cache.sync_time(&*mount.drive, "/note").is_err());
                assert_eq!(Local::item(&path)?.modified, replacement.modified);
            } else {
                assert_eq!(attr.size, replacement.size);
                assert_eq!(Some(job.version), replacement.version);
                mount.cache.sync_time(&*mount.drive, "/note")?;
                assert_eq!(Local::item(&path)?.modified, time);
            }
        }
        Ok(())
    }

    #[test]
    fn disconnect_stops_background_refresh_before_the_next_page() -> Result<()> {
        use crate::drive::{Drive, Item, Replacement, Version};
        use fuser::Filesystem;
        use std::{fs::File, path::Path};

        struct Paged {
            local: Local,
            started: mpsc::Sender<()>,
            resume: Mutex<mpsc::Receiver<()>>,
            cancelled: mpsc::Sender<bool>,
        }
        impl Drive for Paged {
            fn identity(&self) -> String {
                self.local.identity()
            }
            fn list(&self, path: &str) -> Result<Listing> {
                self.local.list(path)
            }
            fn prefetch_listing(
                &self,
                _: &str,
                folder: Option<&str>,
                allow: &dyn Fn() -> bool,
            ) -> Result<(Listing, Shortcuts)> {
                assert!(folder.is_none() && allow());
                self.started.send(())?;
                self.resume.lock().recv_timeout(Duration::from_secs(5))?;
                self.cancelled.send(!allow())?;
                anyhow::bail!("interrupted listing")
            }
            fn download(&self, _: &str, _: &Version, _: &mut File) -> Result<()> {
                unreachable!()
            }
            fn read_range(&self, _: &str, _: &Item, _: u64, _: &mut [u8]) -> Result<()> {
                unreachable!()
            }
            fn upload(&self, _: &str, _: Option<&Version>, _: &Path) -> Result<Item> {
                unreachable!()
            }
            fn mkdir(&self, _: &str) -> Result<()> {
                unreachable!()
            }
            fn rename(
                &self,
                _: &str,
                _: &str,
                _: &Version,
                _: Option<Replacement<'_>>,
            ) -> Result<Item> {
                unreachable!()
            }
            fn remove_file(&self, _: &str, _: &Version) -> Result<()> {
                unreachable!()
            }
        }
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("existing"), b"saved")?;
        let (started, first) = mpsc::channel();
        let (resume, next) = mpsc::channel();
        let (cancelled, result) = mpsc::channel();
        let drive = Paged {
            local: Local(root),
            started,
            resume: Mutex::new(next),
            cancelled,
        };
        let mut mount = Mount::new(
            Box::new(drive),
            Cache::open(&tmp.path().join("cache"), 0)?,
            false,
            Duration::from_secs(60),
        )?;
        let root = mount.index.lock().nodes[0].clone();
        mount.with_listing(&root, true, |_| ())?;
        let cache = mount.cache.clone();
        let before = cache.snapshot("/")?.unwrap();
        mount.refresh = Some(Refresh::start(&mount)?);
        mount.refresh.as_ref().unwrap().queue.schedule(&root);
        first.recv_timeout(Duration::from_secs(5))?;
        mount.destroy();
        resume.send(())?;
        assert!(result.recv_timeout(Duration::from_secs(5))?);
        drop(mount);
        assert_eq!(cache.snapshot("/")?, Some(before));
        Ok(())
    }

    #[test]
    fn warmup_stops_after_two_levels_and_browsing_adds_one() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        std::fs::create_dir_all(root.join("a/b/c"))?;
        std::fs::write(root.join("file"), b"contents")?;
        let mount = Mount::new(
            Box::new(Local(root)),
            Cache::open(&tmp.path().join("cache"), 0)?,
            false,
            Duration::from_secs(60),
        )?;
        let refresh = Refresh::start(&mount)?;
        let wait = |path: &str| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            while mount.cache.browse_snapshot(path)?.is_none() {
                assert!(Instant::now() < deadline, "missing {path}");
                thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        };
        refresh.queue.warm(&mount);
        wait("/a")?;
        assert!(
            mount
                .cache
                .browse_snapshot("/")?
                .unwrap()
                .items
                .contains_key("file")
        );
        assert!(!mount.index.lock().paths.contains_key("/file"));
        assert!(!mount.index.lock().paths.contains_key("/a/b"));
        let child = mount.index.lock().register("/a/b".into());
        refresh.queue.ahead(vec![child], false);
        wait("/a/b")?;
        assert!(!mount.index.lock().paths.contains_key("/a/b/c"));
        Ok(())
    }

    #[test]
    fn latest_browse_supersedes_counts_and_preserves_warmup() {
        let mut index = Index::default();
        let queue = Queue::default();
        queue.ahead(vec![index.register("/root".into())], true);
        queue.ahead(vec![index.register("/root/old".into())], false);
        queue.ahead(vec![index.register("/root/new".into())], false);
        queue.schedule(&index.register("/dirty".into()));
        let state = queue.state.lock();
        let paths: Vec<_> = state.pending.iter().map(|j| j.node.path.as_str()).collect();
        assert_eq!(paths, ["/dirty", "/root/new", "/root"]);
    }

    #[test]
    fn renamed_nodes_and_baseline_resets_reject_completed_flights() {
        let mut index = Index::default();
        let queue = Queue::default();
        let old = index.register("/old".into());
        let sender = queue.begin(&old, 0);
        sender.send(Ok(Page::default())).unwrap();
        index.relocate("/old", Some("/new"));
        let new = index.register("/new".into());
        assert_eq!(old.ino, new.ino);
        assert!(queue.join(&new).is_none());
        queue.reset_flight();
        assert!(queue.join(&old).is_none());
        assert!(!queue.allow_page(&old, 0));
    }

    #[test]
    fn explicit_probe_retires_an_older_speculative_response() -> Result<()> {
        for desktop in [true, false] {
            let tmp = tempfile::tempdir()?;
            let remote = tmp.path().join("remote");
            std::fs::create_dir(&remote)?;
            let mut mount = Mount::new(
                Box::new(Local(remote.clone())),
                Cache::open(&tmp.path().join("cache"), 0)?,
                true,
                Duration::from_secs(60),
            )?;
            mount.refresh = Some(Refresh::start(&mount)?);
            let node = mount.index.lock().nodes[0].clone();
            let queue = &mount.refresh.as_ref().unwrap().queue;
            let sender = queue.begin(&node, 0);
            std::fs::write(remote.join("new"), b"")?;
            let listing = if desktop {
                Actions::new(&mount).fetch("/", Instant::now(), &false.into(), Fetch::Desktop)?
            } else {
                mount.with_listing(&node, false, Clone::clone)?
            };
            assert!(listing.contains_key("new"));
            assert!(!queue.allow_page(&node, 0));
            assert!(sender.send(Ok(Page::default())).is_err());
        }
        Ok(())
    }

    #[test]
    fn replaced_folder_rejects_late_page_and_retries_by_id() -> Result<()> {
        use crate::drive::{Drive, Item, Replacement, Version};
        use std::{fs::File, path::Path};

        // A path lookup sees a transient occupant. By the time verification
        // reads the parent, it names the intended replacement again.
        struct Swapped(Local);
        impl Drive for Swapped {
            fn identity(&self) -> String {
                self.0.identity()
            }
            fn list(&self, path: &str) -> Result<Listing> {
                self.0
                    .list(if path == "/child" { "/transient" } else { path })
            }
            fn list_folder_id(&self, path: &str, id: &str) -> Result<(Listing, Shortcuts)> {
                // The former occupant is still accessible by ID, so the
                // post-listing path check must reject it independently.
                if id == "intermediate" {
                    return Ok((self.0.list("/transient")?, Shortcuts::new()));
                }
                self.0.list_folder_id(path, id)
            }
            fn download(&self, _: &str, _: &Version, _: &mut File) -> Result<()> {
                unreachable!()
            }
            fn read_range(&self, _: &str, _: &Item, _: u64, _: &mut [u8]) -> Result<()> {
                unreachable!()
            }
            fn upload(&self, _: &str, _: Option<&Version>, _: &Path) -> Result<Item> {
                unreachable!()
            }
            fn mkdir(&self, _: &str) -> Result<()> {
                unreachable!()
            }
            fn rename(
                &self,
                _: &str,
                _: &str,
                _: &Version,
                _: Option<Replacement<'_>>,
            ) -> Result<Item> {
                unreachable!()
            }
            fn remove_file(&self, _: &str, _: &Version) -> Result<()> {
                unreachable!()
            }
        }
        let tmp = tempfile::tempdir()?;
        let remote = tmp.path().join("remote");
        std::fs::create_dir_all(remote.join("child"))?;
        std::fs::write(remote.join("child/old"), b"old")?;
        let old = Local(remote.clone()).list("/child")?;
        std::fs::create_dir(remote.join("transient"))?;
        std::fs::write(remote.join("transient/unrelated"), b"other")?;
        let mut mount = Mount::new(
            Box::new(Swapped(Local(remote.clone()))),
            Cache::open(&tmp.path().join("cache"), 0)?,
            false,
            Duration::from_secs(60),
        )?;
        mount.refresh = Some(Refresh::start(&mount)?);
        let root = mount.index.lock().nodes[0].clone();
        let child = mount.index.lock().register("/child".into());
        let items = mount.with_listing(&root, true, Clone::clone)?;
        let id = items["child"].version.as_ref().unwrap().id.clone();
        let sender = mount.refresh.as_ref().unwrap().queue.begin(&child, 0);
        // Reproduce the interval between the parent SQL commit and
        // Index::forget. The child's in-memory generation is still current.
        std::fs::rename(remote.join("child"), remote.join("former"))?;
        std::fs::create_dir(remote.join("child"))?;
        std::fs::write(remote.join("child/current"), b"new")?;
        let replacement = mount.drive.list("/")?;
        assert_ne!(id, replacement["child"].version.as_ref().unwrap().id);
        // Do not follow a path that the latest parent no longer contains.
        mount.cache.store_directory("/", &Listing::new())?;
        sender
            .send(Ok((old.clone(), Shortcuts::new(), Some(id.clone()))))
            .unwrap();
        let err = mount.with_listing(&child, true, |_| ()).unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
            Some(libc::ESTALE)
        );
        assert!(mount.cache.snapshot("/child")?.is_none());
        assert!(child.listing.lock().is_none());

        // A second replacement during recovery must not publish an
        // unverified path result, even if the path is readable.
        let mut stale = replacement.clone();
        stale.get_mut("child").unwrap().version.as_mut().unwrap().id = "intermediate".into();
        mount.cache.store_directory("/", &stale)?;
        let sender = mount.refresh.as_ref().unwrap().queue.begin(&child, 0);
        sender
            .send(Ok((old.clone(), Shortcuts::new(), Some(id.clone()))))
            .unwrap();
        let err = mount.with_listing(&child, true, |_| ()).unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
            Some(libc::ESTALE)
        );
        assert!(mount.cache.snapshot("/child")?.is_none());
        assert!(child.listing.lock().is_none());

        let sender = mount.refresh.as_ref().unwrap().queue.begin(&child, 0);
        mount.cache.store_directory("/", &replacement)?;
        assert!(
            mount
                .cache
                .store_verified_listing("/child", &old, None, Some(&id))
                .is_err()
        );
        assert!(mount.cache.snapshot("/child")?.is_none());
        sender.send(Ok((old, Shortcuts::new(), Some(id)))).unwrap();
        let items = mount.with_listing(&child, true, Clone::clone)?;
        assert!(items.contains_key("current"));
        assert!(!items.contains_key("old"));
        assert!(!items.contains_key("unrelated"));
        assert_eq!(mount.cache.browse_snapshot("/child")?.unwrap().items, items);

        Ok(())
    }

    #[test]
    fn stale_child_id_is_skipped_until_parent_is_verified_again() -> Result<()> {
        for missing in [false, true] {
            let tmp = tempfile::tempdir()?;
            let remote = tmp.path().join("remote");
            std::fs::create_dir_all(remote.join("child"))?;
            let mount = Mount::new(
                Box::new(Local(remote.clone())),
                Cache::open(&tmp.path().join("cache"), 0)?,
                false,
                Duration::from_secs(60),
            )?;
            let root = mount.index.lock().nodes[0].clone();
            let child = mount.index.lock().register("/child".into());
            mount.with_listing(&root, true, |_| ())?;
            std::fs::rename(remote.join("child"), remote.join("former"))?;
            if !missing {
                std::fs::create_dir(remote.join("child"))?;
            }
            let actions = Actions::new(&mount);
            let queue = Queue::default();
            let fetch = || {
                let generation = child.invalidations.load(Ordering::Relaxed);
                actions.fetch(
                    "/child",
                    Instant::now(),
                    &queue.stop,
                    Fetch::Prefetch(&child, generation, &queue),
                )
            };
            let err = fetch().unwrap_err();
            if missing {
                assert_eq!(
                    err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
                    Some(libc::ENOENT)
                );
            } else {
                assert!(err.is::<crate::drive::FolderChanged>());
            }
            queue.flight.lock().take();
            queue.state.lock().attempted = false;
            fetch()?;
            assert!(!queue.state.lock().attempted);
            assert!(mount.cache.snapshot("/child")?.is_none());

            std::fs::create_dir_all(remote.join("child"))?;
            std::fs::write(remote.join("child/current"), b"new")?;
            actions.fetch("/", Instant::now(), &queue.stop, Fetch::Desktop)?;
            assert!(fetch()?.contains_key("current"));
        }
        Ok(())
    }

    #[test]
    fn failed_parent_refresh_does_not_authorize_expired_children() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let remote = tmp.path().join("remote");
        std::fs::create_dir_all(remote.join("child"))?;
        let mount = Mount::new(
            Box::new(Local(remote.clone())),
            Cache::open(&tmp.path().join("cache"), 0)?,
            false,
            Duration::from_secs(10),
        )?;
        let root = mount.index.lock().nodes[0].clone();
        mount.with_listing(&root, true, |_| ())?;
        root.listing.lock().as_mut().unwrap().0 = Some(Instant::now() - Duration::from_secs(20));
        let actions = Actions::new(&mount);
        let queue = Queue::default();
        std::fs::rename(&remote, tmp.path().join("unavailable"))?;
        assert!(
            actions
                .fetch(
                    "/",
                    Instant::now(),
                    &queue.stop,
                    Fetch::Background(&root, 0)
                )
                .is_err()
        );
        // Even if the old path is reachable again, do not contact it.
        std::fs::create_dir_all(remote.join("child"))?;
        let child = mount.index.lock().register("/child".into());
        actions.fetch(
            "/child",
            Instant::now(),
            &queue.stop,
            Fetch::Prefetch(&child, 0, &queue),
        )?;
        assert!(!queue.state.lock().attempted);
        assert!(mount.cache.snapshot("/child")?.is_none());
        Ok(())
    }

    #[test]
    fn confirmed_file_upload_preserves_verified_siblings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let remote = tmp.path().join("remote");
        std::fs::create_dir_all(remote.join("first"))?;
        std::fs::create_dir_all(remote.join("second"))?;
        let mut mount = Mount::new(
            Box::new(Local(remote)),
            Cache::open(&tmp.path().join("cache"), 0)?,
            true,
            Duration::from_secs(60),
        )?;
        let refresh = Refresh::start(&mount)?;
        let pending = refresh.queue.clone();
        pending.state.lock().paused = Some(Instant::now() + Duration::from_secs(60));
        mount.refresh = Some(refresh);
        let mount = mount.with_write_back()?;
        let root = mount.index.lock().nodes[0].clone();
        mount.with_listing(&root, true, |_| ())?;
        let stamp = root.listing.lock().as_ref().unwrap().0;
        let actions = Actions::new(&mount);
        let queue = Queue::default();
        let warm = |path: &str| -> Result<()> {
            let child = mount.index.lock().register(path.into());
            actions.fetch(
                path,
                Instant::now(),
                &queue.stop,
                Fetch::Prefetch(&child, 0, &queue),
            )?;
            assert!(mount.cache.browse_snapshot(path)?.is_some());
            Ok(())
        };
        warm("/first")?;
        pending.browsed(&root);
        let file = mount
            .cache
            .acquire(&*mount.drive, "/new", None, true, true)?;
        mount.cache.enqueue("/new", &file, None)?;
        mount.cache.release("/new")?;
        mount.uploads.as_ref().unwrap().schedule("/new");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !root.listing.lock().as_ref().unwrap().1.contains_key("new") {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(root.listing.lock().as_ref().unwrap().0, stamp);
        {
            let state = pending.state.lock();
            let refresh = &state.pending[0];
            assert_eq!(
                refresh.generation,
                root.invalidations.load(Ordering::Relaxed)
            );
            assert!(refresh.priority == Priority::Browse);
        }
        warm("/second")
    }

    #[test]
    fn completed_upload_invalidates_a_cold_listing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let remote = tmp.path().join("remote");
        std::fs::create_dir(&remote)?;
        let mount = Mount::new(
            Box::new(Local(remote.clone())),
            Cache::open(&tmp.path().join("cache"), 0)?,
            true,
            Duration::from_secs(60),
        )?
        .with_write_back()?;
        let path = "/new";
        let file = mount.cache.acquire(&*mount.drive, path, None, true, true)?;
        mount.cache.enqueue(path, &file, None)?;
        mount.cache.release(path)?;
        let root = mount.index.lock().nodes[0].clone();
        let queue = Queue::default();
        let generation = root.invalidations.load(Ordering::Relaxed);
        let sender = queue.begin(&root, generation);
        mount.uploads.as_ref().unwrap().schedule(path);
        let deadline = Instant::now() + Duration::from_secs(5);
        while root.invalidations.load(Ordering::Relaxed) == generation {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(remote.join("new").exists());
        sender.send(Ok(Page::default())).unwrap();
        assert!(queue.join(&root).is_none());
        Ok(())
    }

    #[test]
    fn idle_pages_yield_to_new_lookahead() {
        let mut index = Index::default();
        let queue = Queue::default();
        let node = index.register("/".into());
        queue.enqueue(&node, Priority::Warm);
        let _job = queue.next().unwrap();
        let _sender = queue.begin(&node, 0);
        assert!(queue.allow_page(&node, 0));
        queue.ahead(vec![index.register("/child".into())], true);
        assert!(queue.allow_page(&node, 0));
        queue.ahead(vec![index.register("/active".into())], false);
        assert!(!queue.allow_page(&node, 0));
    }

    #[test]
    fn navigation_stops_old_pages_unless_a_reader_joined() {
        let mut index = Index::default();
        let queue = Queue::default();
        let node = index.register("/a".into());
        queue.enqueue(&node, Priority::Ahead);
        let _job = queue.next().unwrap();
        let sender = queue.begin(&node, 0);
        assert!(queue.allow_page(&node, 0));
        queue.ahead(vec![index.register("/b".into())], false);
        assert!(!queue.allow_page(&node, 0));
        thread::scope(|scope| {
            let reader = scope.spawn(|| queue.join(&node));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !queue.allow_page(&node, 0) {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            node.invalidations.fetch_add(1, Ordering::Relaxed);
            sender.send(Ok(Page::default())).unwrap();
            let result = reader.join().unwrap().unwrap();
            assert_eq!(
                result
                    .unwrap_err()
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::ESTALE)
            );
        });
    }

    #[test]
    fn joined_failure_does_not_fall_back_to_a_second_listing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut mount = Mount::new(
            Box::new(Local(tmp.path().to_owned())),
            Cache::open(&tmp.path().join("cache"), 0)?,
            false,
            Duration::from_secs(60),
        )?;
        mount.refresh = Some(Refresh::start(&mount)?);
        let root = mount.index.lock().nodes[0].clone();
        let sender = mount.refresh.as_ref().unwrap().queue.begin(&root, 0);
        sender
            .send(Err(
                anyhow::anyhow!("Throttled").context(RetryAfter(Duration::from_secs(5)))
            ))
            .unwrap();
        let result = mount.with_listing(&root, true, |_| ());
        assert!(result.unwrap_err().is::<RetryAfter>());
        assert!(mount.cache.browse_snapshot("/")?.is_none());
        Ok(())
    }

    #[test]
    fn foreground_can_take_over_a_matching_flight() {
        let mut index = Index::default();
        let queue = Queue::default();
        let node = index.register("/a".into());
        let sender = queue.begin(&node, 0);
        let _foreground = queue.foreground();
        assert!(!queue.allow_page(&node, 0));
        assert!(queue.join(&index.register("/other".into())).is_none());
        thread::scope(|scope| {
            let reader = scope.spawn(|| queue.join(&node));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !queue.allow_page(&node, 0) {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            sender.send(Ok(Page::default())).unwrap();
            assert!(reader.join().unwrap().is_some());
        });
        let sender = queue.begin(&node, 0);
        sender.send(Ok(Page::default())).unwrap();
        assert!(queue.join(&node).is_some());
        let _sender = queue.begin(&node, 0);
        node.invalidations.fetch_add(1, Ordering::Relaxed);
        assert!(queue.join(&node).is_none());
        assert!(!queue.allow_page(&node, 0));
    }

    #[test]
    fn speculative_children_do_not_request_delta_refresh() {
        let mut index = Index::default();
        let root = index.register("/".into());
        let child = index.register("/former".into());
        let queue = Queue::default();
        queue.enqueue(&root, Priority::Warm);
        let _active = queue.next().unwrap();
        queue.ahead(vec![child.clone()], true);
        assert!(!queue.refresh_requested(&root));
        assert!(!queue.refresh_requested(&child));
        queue.browsed(&root);
        assert!(queue.refresh_requested(&root));
        assert!(
            queue
                .state
                .lock()
                .pending
                .iter()
                .all(|j| j.node.ino != root.ino)
        );
    }

    #[test]
    fn reconnect_stops_only_speculative_pages() {
        let uploads = Arc::new(super::super::WriteBack::default());
        let queue = Queue::default();
        queue.state.lock().uploads = Some(Arc::downgrade(&uploads));
        let root = Index::default().register("/".into());
        queue.enqueue(&root, Priority::Warm);
        let job = queue.next().unwrap();
        let _sender = queue.begin(&root, job.generation);
        assert!(queue.allow_page(&root, job.generation));
        uploads.reconnect("/file", Duration::from_secs(60));
        assert!(!queue.allow_page(&root, job.generation));
        queue.browsed(&root);
        assert!(queue.allow_page(&root, job.generation));
    }

    #[test]
    fn local_prefetch_backoff_only_delays_speculation() {
        let queue = Queue::default();
        let mut index = Index::default();
        let now = Instant::now();
        let delay = Duration::from_secs(30);
        let local = anyhow::anyhow!("unavailable").context(crate::drive::ListingBackoff(delay));
        queue.state.lock().backoff(&local, now, true);
        queue.ahead(vec![index.register("/cold".into())], false);
        let requested = index.register("/requested".into());
        queue.browsed(&requested);
        assert!(queue.state.lock().paused.is_none());
        assert_eq!(queue.next().unwrap().node.ino, requested.ino);
        let mut state = queue.state.lock();
        assert_eq!(state.speculative_pause, Some(now + delay));
        let server = anyhow::anyhow!("busy").context(RetryAfter(delay));
        state.backoff(&server, now, true);
        assert_eq!(state.paused, Some(now + delay));
    }

    #[test]
    fn synchronous_unlink_rebuilds_invalidated_parent_for_requested_refresh() -> Result<()> {
        for priority in [Priority::Delta, Priority::Browse] {
            let tmp = tempfile::tempdir()?;
            let remote = tmp.path().join("remote");
            std::fs::create_dir(&remote)?;
            std::fs::write(remote.join("removed"), b"old")?;
            let mut mount = Mount::new(
                Box::new(Local(remote.clone())),
                Cache::open(&tmp.path().join("cache"), 0)?,
                true,
                Duration::from_secs(60),
            )?;
            mount.refresh = Some(Refresh::start(&mount)?);
            let queue = &mount.refresh.as_ref().unwrap().queue;
            let root = mount.index.lock().nodes[0].clone();
            mount.with_listing(&root, true, |_| ())?;
            queue.state.lock().paused = Some(Instant::now() + Duration::from_secs(60));
            queue.enqueue(&root, priority);
            mount.change_name(None, root.ino, std::ffi::OsStr::new("removed"))?;
            assert!(mount.cache.browse_snapshot("/")?.is_none());
            std::fs::write(remote.join("unrelated"), b"new")?;
            queue.state.lock().paused = None;
            queue.ready.notify_one();
            let deadline = Instant::now() + Duration::from_secs(5);
            while queue.refresh_requested(&root) {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            let items = mount
                .cache
                .browse_snapshot("/")?
                .expect("refresh skipped")
                .items;
            assert!(!items.contains_key("removed"));
            assert!(items.contains_key("unrelated"));
        }
        Ok(())
    }

    #[test]
    fn fast_recovery_retries_interrupted_refresh_only_once() {
        let mut retry = RefreshRetry::default();
        let err = crate::drive::error(libc::ENETDOWN);
        assert!(!retry.retain(&crate::drive::error(libc::EACCES)));
        assert!(!retry.retain(
            &crate::drive::error(libc::ENETDOWN).context(RetryAfter(Duration::from_secs(90)))
        ));
        assert!(retry.retain(&err));
        assert!(!retry.retain(&err));
    }

    #[test]
    fn interrupted_delta_refresh_survives_reconnect_without_a_browse() {
        let queue = Queue::default();
        let mut index = Index::default();
        let node = index.register("/dir".into());
        let other = index.register("/other".into());
        queue.schedule(&node);
        let mut job = queue.next().unwrap();
        queue.schedule(&other);
        let mut state = queue.state.lock();
        let (_, _, priority) = state.active.take().unwrap();
        state.disconnected = true;
        let deadline = Instant::now() + Duration::from_secs(90);
        state.paused = Some(deadline);
        let interrupted = crate::drive::error(libc::ENETDOWN);
        assert!(job.retry.retain(&interrupted));
        state.retain_interrupted(job, priority);
        assert_eq!(state.paused, Some(deadline));
        assert_eq!(state.pending.len(), 2);
        state.paused = None;
        state.disconnected = false;
        drop(state);
        let mut retry = queue.next().unwrap();
        assert!(retry.priority == Priority::Delta && retry.node.ino == node.ino);
        // Another outage on the same listing must let the sibling run
        // after the next successful root probe.
        let mut state = queue.state.lock();
        state.disconnected = true;
        state.active = None;
        assert!(!retry.retry.retain(&interrupted));
        state.disconnected = false;
        drop(state);
        assert_eq!(queue.next().unwrap().node.ino, other.ino);
    }

    #[test]
    fn member_changes_preserve_active_and_pending_refresh_priorities() {
        let mut index = Index::default();
        let queue = Queue::default();
        let src = index.register("/src".into());
        let dst = index.register("/dst".into());
        let cold = index.register("/cold".into());
        queue.browsed(&src);
        queue.schedule(&dst);
        let _active = queue.next().unwrap();
        queue.member_changed(&src);
        queue.member_changed(&dst);
        queue.member_changed(&cold);
        let state = queue.state.lock();
        assert_eq!(state.pending.len(), 2);
        for (job, node, priority) in [
            (&state.pending[0], src, Priority::Browse),
            (&state.pending[1], dst, Priority::Delta),
        ] {
            assert!(Arc::ptr_eq(&job.node, &node));
            assert!(job.priority == priority);
            assert_eq!(job.generation, node.invalidations.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn full_queue_preserves_active_refresh_across_member_changes() {
        for priority in [Priority::Delta, Priority::Browse] {
            let queue = Queue::default();
            let mut index = Index::default();
            let parent = index.register("/parent".into());
            queue.enqueue(&parent, priority);
            let _active = queue.next().unwrap();
            for i in 0..CAPACITY {
                queue.browsed(&index.register(format!("/{i}")));
            }
            queue.member_changed(&parent);
            queue.state.lock().active = None;
            assert!(queue.refresh_requested(&parent));
            let changed = Instant::now();
            queue.state.lock().rerun.as_mut().unwrap().queued = changed - Duration::from_secs(1);
            queue.member_changed(&parent);
            assert_eq!(queue.state.lock().pending.len(), CAPACITY);
            for i in 0..CAPACITY {
                assert_eq!(queue.next().unwrap().node.path, format!("/{i}"));
            }
            assert_eq!(queue.state.lock().pending.len(), 1);
            let retry = queue.next().unwrap();
            assert!(Arc::ptr_eq(&retry.node, &parent));
            assert!(retry.priority == priority);
            assert_eq!(retry.generation, 2);
            assert!(retry.queued >= changed);
            assert!(queue.state.lock().rerun.is_none());
        }
    }

    #[test]
    fn superseded_warmup_does_not_discard_pending_delta_refresh() {
        let mut index = Index::default();
        let root = index.register("/".into());
        let queue = Queue::default();
        queue.enqueue(&root, Priority::Warm);
        let job = queue.next().unwrap();
        let _sender = queue.begin(&root, job.generation);
        queue.ahead(vec![index.register("/other/nested".into())], false);
        root.invalidations.fetch_add(1, Ordering::Relaxed);
        queue.schedule(&root);
        queue.reset_flight();
        let state = queue.state.lock();
        assert!(state.superseded);
        let job = &state.pending[0];
        assert!(job.priority == Priority::Delta);
        assert_eq!(job.generation, root.invalidations.load(Ordering::Relaxed));
    }

    #[test]
    fn active_promotion_keeps_expansion_across_delta_reset() {
        let root = Index::default().register("/".into());
        let queue = Queue::default();
        queue.enqueue(&root, Priority::Warm);
        let job = queue.next().unwrap();
        let _sender = queue.begin(&root, job.generation);
        queue.browsed(&root);
        assert!(queue.allow_page(&root, job.generation));
        assert!(queue.state.lock().pending.is_empty());
        queue.reset_flight();
        let state = queue.state.lock();
        assert_eq!(state.pending.len(), 1);
        let retry = &state.pending[0];
        assert!(retry.warm && retry.priority == Priority::Browse);
        assert_eq!(retry.generation, root.invalidations.load(Ordering::Relaxed));
    }

    #[test]
    fn promotion_preserves_root_expansion() {
        let root = Index::default().register("/".into());
        let queue = Queue::default();
        queue.enqueue(&root, Priority::Warm);
        queue.browsed(&root);
        let job = queue.next().unwrap();
        assert!(job.warm && job.priority == Priority::Browse);
    }

    #[test]
    fn browsing_promotes_once_and_keeps_the_latest_generation() {
        let mut index = Index::default();
        let first = index.register("/a".into());
        let second = index.register("/b".into());
        let queue = Queue::default();
        queue.schedule(&first);
        queue.schedule(&second);
        queue.browsed(&second);
        let changed = Instant::now();
        queue.state.lock().pending[0].queued = changed - Duration::from_secs(1);
        second.invalidations.fetch_add(1, Ordering::Relaxed);
        queue.schedule(&second);
        let state = queue.state.lock();
        assert_eq!(state.pending.len(), 2);
        assert_eq!(state.pending[0].node.ino, second.ino);
        assert_eq!(state.pending[0].generation, 1);
        assert!(state.pending[0].queued >= changed);
        assert_eq!(state.pending[1].node.ino, first.ino);
    }

    #[test]
    fn browsing_takes_precedence_even_when_full() {
        let mut index = Index::default();
        let queue = Queue::default();
        for i in 0..CAPACITY {
            queue.schedule(&index.register(format!("/{i}")));
        }
        queue.browsed(&index.register("/active".into()));
        queue.schedule(&index.register("/overflow".into()));
        let state = queue.state.lock();
        assert_eq!(state.pending.len(), CAPACITY);
        assert_eq!(state.pending[0].node.path, "/active");
        assert_eq!(state.pending[1].node.path, "/0");
        assert_eq!(
            state.pending[CAPACITY - 1].node.path,
            format!("/{}", CAPACITY - 2)
        );
    }
}
