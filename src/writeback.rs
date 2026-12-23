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

#[derive(Default)]
struct State {
    // Each scheduled path has one deadline and is either in timers or
    // waiting for a specific job. Avoid scanning the queue under the lock
    // shared with foreground fsync, especially during a large tree copy.
    deadlines: HashMap<String, Instant>,
    timers: BTreeSet<(Instant, String)>,
    waiting: HashMap<String, Vec<String>>,
    running: HashSet<String>,
    stopping: bool,
}

impl State {
    fn schedule(&mut self, path: String, when: Instant) {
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
            let (_, path) = self.timers.pop_first().unwrap();
            let parent = crate::drive::split(&path).0;
            // A second save may arrive while this name is still uploading.
            // A child can also become due before its parent finishes.
            let blocker = if self.running.contains(&path) {
                path.as_str()
            } else if self.running.contains(parent) || self.deadlines.contains_key(parent) {
                parent
            } else {
                self.deadlines.remove(&path);
                self.running.insert(path.clone());
                return Some(path);
            };
            self.waiting.entry(blocker.into()).or_default().push(path);
        }
        None
    }

    fn finish(&mut self, path: &str) {
        self.running.remove(path);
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

struct Reservation<'a>(&'a Queue, String);

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.0.state.lock().finish(&self.1);
        self.0.changed.notify_all();
        self.0.finished.notify_all();
    }
}

impl Queue {
    fn next(&self) -> Option<Reservation<'_>> {
        let mut state = self.state.lock();
        loop {
            if let Some(path) = state.take_due() {
                return Some(Reservation(self, path));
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
    pub fn start(upload: impl Fn(&str) -> Result<()> + Send + Sync + 'static) -> Result<Self> {
        let mut pool = Self::default();
        let upload = Arc::new(upload);
        for i in 0..WORKERS {
            let queue = pool.queue.clone();
            let upload = upload.clone();
            let worker = thread::Builder::new().name(format!("onedrive-up-{i}")).spawn(move || {
                while let Some(job) = queue.next() {
                    let path = &job.1;
                    if let Err(e) = upload(path) {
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

    pub fn schedule_move(&self, path: &str) {
        let mut state = self.queue.state.lock();
        state.expedite_folder(crate::drive::split(path).0);
        state.schedule(path.into(), Instant::now());
        self.queue.changed.notify_all();
    }

    pub fn rescheduler(&self) -> impl Fn(&str) + Send + 'static + use<> {
        let queue = self.queue.clone();
        move |path| {
            queue.state.lock().schedule(path.into(), Instant::now());
            queue.changed.notify_one();
        }
    }

    pub fn wait_for_move(&self, path: &str) {
        let until = Instant::now() + Duration::from_secs(30);
        let mut state = self.queue.state.lock();
        while state.running.contains(path) {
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

    // Called without namespace or inode locks so a worker can publish the
    // folder. The caller rechecks the journal on completion or timeout.
    pub fn wait_for_folder(&self, path: &str) {
        let until = Instant::now() + Duration::from_secs(30);
        let queue = &self.queue;
        let mut state = queue.state.lock();
        state.expedite_folder(path);
        queue.changed.notify_all();
        while state.running.contains(path) || state.deadlines.contains_key(path) {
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
        let pool = WriteBack::start(move |path| {
            tx.send(path.to_owned())?;
            wait.lock().recv_timeout(Duration::from_secs(5))?;
            Ok(())
        })?;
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
