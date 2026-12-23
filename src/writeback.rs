//! SQLite owns the durable queue. Workers share debounce deadlines and
//! reserve names while uploading, without holding the queue lock over I/O.
use anyhow::Result;
use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DELAY: Duration = Duration::from_secs(2);
const WORKERS: usize = 3;

#[derive(Default)]
struct State {
    deadlines: HashMap<String, Instant>,
    running: HashSet<String>,
    stopping: bool,
}

#[derive(Default)]
struct Queue {
    state: Mutex<State>,
    changed: Condvar,
}

struct Reservation<'a>(&'a Queue, String);

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.0.state.lock().running.remove(&self.1);
        self.0.changed.notify_all();
    }
}

impl Queue {
    fn next(&self) -> Option<Reservation<'_>> {
        let mut state = self.state.lock();
        loop {
            let next = state
                .deadlines
                .iter()
                .filter(|(path, _)| {
                    // mkdir is scheduled before its name is returned to
                    // FUSE. Release children only after its worker finishes.
                    let parent = crate::drive::split(path).0;
                    !state.running.contains(*path)
                        && !state.running.contains(parent)
                        && !state.deadlines.contains_key(parent)
                })
                .min_by_key(|(_, when)| **when);
            match next {
                Some((path, when)) if state.stopping || *when <= Instant::now() => {
                    let path = path.clone();
                    state.deadlines.remove(&path);
                    state.running.insert(path.clone());
                    return Some(Reservation(self, path));
                }
                Some((_, when)) => {
                    let until = *when;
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
                        eprintln!("Background upload failed for {path:?}: {e:#}. Check status before continuing.");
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
            .deadlines
            .insert(path.into(), Instant::now() + DELAY);
        self.queue.changed.notify_one();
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
