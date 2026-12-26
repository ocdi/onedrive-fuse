//! One low-priority listing at a time. Repeated getattr calls on the same
//! folder must neither queue duplicate pages nor wait behind a Graph call.
use super::{Mount, Node, actions::Actions};
use crate::drive::RetryAfter;
use anyhow::Result;
use parking_lot::{Condvar, Mutex};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

struct Job {
    node: Arc<Node>,
    generation: u64,
    queued: Instant,
}

#[derive(Default)]
struct State {
    pending: VecDeque<Job>,
    active: Option<(fuser::INodeNo, u64)>,
    retry: HashMap<fuser::INodeNo, Instant>,
    paused: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Queue {
    state: Mutex<State>,
    ready: Condvar,
    stop: AtomicBool,
}

impl Queue {
    pub(super) fn contains(&self, node: &Node) -> bool {
        let state = self.state.lock();
        state.active.is_some_and(|(ino, _)| ino == node.ino)
            || state.pending.iter().any(|j| j.node.ino == node.ino)
    }

    pub(super) fn schedule(&self, node: &Arc<Node>) {
        let generation = node.invalidations.load(Ordering::Relaxed);
        let mut state = self.state.lock();
        let queued = Instant::now();
        if state.active == Some((node.ino, generation))
            || state.retry.get(&node.ino).is_some_and(|due| *due > queued)
        {
            return;
        }
        if let Some(job) = state.pending.iter_mut().find(|j| j.node.ino == node.ino) {
            job.generation = generation;
            job.node = node.clone();
            return;
        }
        if state.pending.len() < 128 {
            state.pending.push_back(Job {
                node: node.clone(),
                generation,
                queued,
            });
            self.ready.notify_one();
        }
    }

    fn next(&self) -> Option<Job> {
        let mut state = self.state.lock();
        while !self.stop.load(Ordering::Acquire) {
            if let Some(due) = state.paused
                && due > Instant::now()
            {
                self.ready.wait_until(&mut state, due);
            } else if let Some(job) = state.pending.pop_front() {
                state.active = Some((job.node.ino, job.generation));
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
        let queue = Arc::new(Queue::default());
        let jobs = queue.clone();
        let worker = thread::Builder::new()
            .name("onedrive-list".into())
            .spawn(move || {
                while let Some(job) = jobs.next() {
                    let result = actions.fetch(
                        &job.node.path,
                        job.queued,
                        &jobs.stop,
                        super::actions::Fetch::Background(&job.node, job.generation),
                    );
                    let mut state = jobs.state.lock();
                    state.active = None;
                    state.retry.remove(&job.node.ino);
                    if let Err(err) = result {
                        let now = Instant::now();
                        if let Some(delay) = err.downcast_ref::<RetryAfter>() {
                            state.paused = now.checked_add(delay.0);
                        }
                        if job.node.invalidations.load(Ordering::Relaxed) == job.generation {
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
}

impl Drop for Refresh {
    fn drop(&mut self) {
        {
            let _guard = self.queue.state.lock();
            self.queue.stop.store(true, Ordering::Release);
            self.queue.ready.notify_one();
        }
        if self.worker.take().unwrap().join().is_err() {
            event!("directory refresh worker stopped unexpectedly");
        }
    }
}
