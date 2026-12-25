//! Files counts shortcuts serially before loading emblems. Recheck a
//! previously visited destination root without blocking those counts.
use super::{Entry, Listing, Mount, Shared};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(super) struct Snapshot {
    pub listing: Listing,
    pub checked: Instant,
    pub revision: u64,
    queued: bool,
}

impl Snapshot {
    pub fn new(listing: Listing, revision: u64) -> Self {
        Self {
            listing,
            checked: Instant::now(),
            revision,
            queued: false,
        }
    }
}

struct Job {
    entry: Arc<Entry>,
    checked: Instant,
    revision: u64,
}

pub(in crate::fs) struct Refresh {
    sender: Option<SyncSender<Job>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Refresh {
    pub(in crate::fs) fn start(shared: Arc<Shared>, mount: &Mount) -> io::Result<Self> {
        let (sender, jobs) = sync_channel::<Job>(128);
        let drive = mount.drive.clone();
        let notifier = mount.notifier.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::Builder::new()
            .name("onedrive-owner".into())
            .spawn(move || {
                for job in jobs {
                    if stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let current = |cached: &Option<Snapshot>| {
                        cached
                            .as_ref()
                            .is_some_and(|s| s.checked == job.checked && s.queued)
                            && shared.registry.read().revision(&job.entry.key) == job.revision
                    };
                    if !current(&job.entry.children.lock()) {
                        continue;
                    }
                    let result = shared.fetch_children(&*drive, &job.entry);
                    let mut cached = job.entry.children.lock();
                    // An edit clears this snapshot, a foreground check replaces
                    // it, and a new shortcut map changes the revision.
                    if !cached
                        .as_ref()
                        .is_some_and(|s| s.checked == job.checked && s.queued)
                    {
                        continue;
                    }
                    let previous = cached.take().unwrap();
                    let changed = match result {
                        Ok(listing)
                            if shared.registry.read().revision(&job.entry.key) == job.revision =>
                        {
                            let changed = previous.listing != listing;
                            *cached = Some(Snapshot::new(listing, job.revision));
                            changed
                        }
                        _ => {
                            event!("shared directory refresh failed; listing discarded");
                            true
                        }
                    };
                    drop(cached);
                    if changed && let Some(notify) = notifier.get() {
                        let _ = notify.inval_inode(job.entry.ino, -1, 0);
                    }
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            stop,
            worker: Some(worker),
        })
    }

    pub(super) fn schedule(&self, entry: &Arc<Entry>, snapshot: &mut Snapshot) -> bool {
        // Never extend the grace period by repeatedly viewing a stale count.
        if snapshot.checked.elapsed() >= Duration::from_secs(300) {
            return false;
        }
        if !snapshot.queued {
            snapshot.queued = self
                .sender
                .as_ref()
                .unwrap()
                .try_send(Job {
                    entry: entry.clone(),
                    checked: snapshot.checked,
                    revision: snapshot.revision,
                })
                .is_ok();
        }
        snapshot.queued
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.sender.take();
        if self.worker.take().unwrap().join().is_err() {
            event!("shared listing worker stopped unexpectedly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn repeat_counts_cannot_extend_expiry_or_claim_a_full_queue() {
        let (sender, jobs) = sync_channel(1);
        let refresh = Refresh {
            sender: Some(sender),
            stop: Arc::default(),
            worker: Some(thread::spawn(|| {})),
        };
        let entry = Shared::default().registry.write().register(
            super::super::CATALOG,
            "owner",
            "/",
            None,
            Shared::placeholder(SystemTime::UNIX_EPOCH, true),
        );
        let mut snapshot = Snapshot::new(Listing::new(), 1);
        assert!(refresh.schedule(&entry, &mut snapshot));
        assert!(refresh.schedule(&entry, &mut snapshot));
        let mut replacement = Snapshot::new(Listing::new(), 2);
        assert!(!refresh.schedule(&entry, &mut replacement));
        assert_eq!(jobs.try_recv().unwrap().revision, 1);
        assert!(refresh.schedule(&entry, &mut replacement));
        assert_eq!(jobs.try_recv().unwrap().revision, 2);

        replacement.checked = Instant::now() - Duration::from_secs(300);
        assert!(!refresh.schedule(&entry, &mut replacement));
        replacement.queued = false;
        assert!(!refresh.schedule(&entry, &mut replacement));
        assert!(jobs.try_recv().is_err());
    }
}
