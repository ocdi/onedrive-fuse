//! Files counts shortcuts serially before loading emblems. Recheck a
//! previously visited shared directory without blocking those counts.
use super::{Entry, Listing, Mount, Shared};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(super) struct Snapshot {
    pub listing: Listing,
    // Include suspend time when deciding whether a refresh is due.
    pub checked: SystemTime,
    pub revision: u64,
    pub(super) queued: bool,
    pub(super) restored: bool,
    pub(super) renewed: bool,
    pub(super) generation: Option<i64>,
    pub(super) listed: i64,
}

impl Snapshot {
    pub fn new(listing: Listing, revision: u64) -> Self {
        let checked = SystemTime::now();
        Self {
            listing,
            checked,
            revision,
            queued: false,
            restored: false,
            renewed: false,
            generation: None,
            listed: checked
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
        }
    }

    pub(super) fn age(&self) -> Duration {
        self.checked.elapsed().unwrap_or(Duration::MAX)
    }
}

struct Job {
    entry: Arc<Entry>,
    checked: SystemTime,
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
        let cache = mount.cache.clone();
        let ttl = mount.ttl.min(Duration::from_secs(15));
        let notifier = mount.notifier.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::Builder::new()
            .name("onedrive-owner".into())
            .spawn(move || {
                'jobs: for mut job in jobs {
                    let mut interrupted = false;
                    let mut retry = crate::fs::browse::RefreshRetry::default();
                    let result = loop {
                        while drive.disconnected() && !stopping.load(Ordering::Acquire) {
                            interrupted = true;
                            thread::park();
                        }
                        if stopping.load(Ordering::Acquire) {
                            break 'jobs;
                        }
                        let prior = {
                            let cached = job.entry.children.lock();
                            let Some(snapshot) = cached.as_ref().filter(|s| s.checked == job.checked && s.queued) else {
                                continue 'jobs;
                            };
                            let registry = shared.registry.read();
                            let revision = registry.revision(&job.entry.key);
                            if !registry.current(&job.entry) || (!interrupted && revision != job.revision) {
                                continue 'jobs;
                            }
                            // Interrupted access checks invalidate all aliases.
                            // Verify again without reusing their old feed stamp.
                            job.revision = revision;
                            (!interrupted).then(|| snapshot.stamp())
                        };
                        let result = shared.check_listing(&*drive, &job.entry, job.revision, ttl, prior);
                        if result.as_ref().is_err_and(|err| retry.retain(err)) {
                            interrupted = true;
                            continue;
                        }
                        break result;
                    };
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
                        Ok(update)
                            if shared.registry.read().revision(&job.entry.key) == job.revision =>
                        {
                            let changed = matches!(&update, super::feed::Update::Listed(listing, _) if previous.listing != *listing);
                            let snapshot = update.apply(Some(previous), job.revision);
                            if snapshot.persist(&shared, &cache, &job.entry).is_ok() {
                                *cached = Some(snapshot);
                            }
                            changed
                        }
                        _ => {
                            event!("shared directory refresh failed; listing discarded");
                            true
                        }
                    };
                    drop(cached);
                    shared.revision.fetch_add(1, Ordering::Release);
                    if changed && let Some(notify) = notifier.get() {
                        let _ = notify.inval_inode(job.entry.ino, -1, 0);
                    }
                }
            })?;
        if let Some(link) = mount.drive.connectivity() {
            let thread = worker.thread().clone();
            link.subscribe(move |down| {
                if !down {
                    thread.unpark();
                }
            });
        }
        Ok(Self {
            sender: Some(sender),
            stop,
            worker: Some(worker),
        })
    }

    pub(super) fn schedule(&self, entry: &Arc<Entry>, snapshot: &mut Snapshot) -> bool {
        // Old counts can be served while we check the destination. A clock
        // rollback still requires a foreground check, as on disk restore.
        if snapshot.checked.elapsed().is_err() {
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
        let worker = self.worker.take().unwrap();
        worker.thread().unpark();
        if worker.join().is_err() {
            event!("shared listing worker stopped unexpectedly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_counts_share_one_check_but_reject_full_queues_and_future_timestamps() {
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
        let checked = SystemTime::now() - Duration::from_secs(7200);
        snapshot.checked = checked;
        assert!(refresh.schedule(&entry, &mut snapshot));
        assert!(refresh.schedule(&entry, &mut snapshot));
        assert_eq!(snapshot.checked, checked);
        let mut replacement = Snapshot::new(Listing::new(), 2);
        assert!(!refresh.schedule(&entry, &mut replacement));
        assert_eq!(jobs.try_recv().unwrap().revision, 1);
        assert!(refresh.schedule(&entry, &mut replacement));
        assert_eq!(jobs.try_recv().unwrap().revision, 2);

        replacement.checked = SystemTime::now() + Duration::from_secs(60);
        replacement.queued = false;
        assert!(!refresh.schedule(&entry, &mut replacement));
        assert!(jobs.try_recv().is_err());
    }
}
