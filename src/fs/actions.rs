//! Nautilus actions and automatic refresh of completed offline pins.
//! Only the mounted client can publish downloads
//! and release cached data safely while opens and write-back are in flight.
use super::{Index, Mount};
use crate::{
    cache::Cache,
    desktop,
    drive::{Drive, Item, Listing, split},
    scope,
};
use anyhow::{Context, Result, ensure};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

mod pin;
mod recycle;
mod refresh;
mod sharing;
pub(super) use refresh::{Queue as PinQueue, Refresh};

pub(super) enum Fetch<'a> {
    Desktop,
    Background(&'a Arc<super::Node>, u64),
    Prefetch(&'a Arc<super::Node>, u64, &'a super::browse::Queue),
    Rmdir(&'a Arc<super::Node>, u64),
}

#[derive(Debug)]
pub(super) struct ListingBusy;

impl std::fmt::Display for ListingBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Listing busy")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Pin,
    Unpin,
    Free,
    View,
    PrepareRecycle,
    Recycle,
}

#[derive(Default, Serialize)]
struct Report {
    done: usize,
    skipped: usize,
    #[serde(skip_serializing_if = "is_zero")]
    running: usize,
    #[serde(skip_serializing_if = "is_zero")]
    busy: usize,
    bytes: u64,
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ticket: Option<String>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

pub(crate) struct Actions {
    prefetch_ttl: Duration,
    browse: Option<Arc<super::browse::Queue>>,
    pin_queue: Arc<PinQueue>,
    write: bool,
    recycle_tree: bool,
    shared: Option<Arc<super::shared::Shared>>,
    cache: Arc<Cache>,
    drive: Arc<dyn Drive>,
    namespace: Arc<RwLock<()>>,
    index: Arc<Mutex<Index>>,
    notifier: Arc<std::sync::OnceLock<fuser::Notifier>>,
}

impl Actions {
    pub(crate) fn new(mount: &Mount) -> Self {
        Self {
            // Speculation only uses recently verified parents, even if
            // healthy delta tracking permits longer reuse for browsing.
            prefetch_ttl: mount.ttl.min(Duration::from_secs(30)),
            browse: mount.refresh.as_ref().map(|r| r.queue.clone()),
            write: mount.write,
            pin_queue: mount.pin_queue.clone(),
            recycle_tree: mount.write && mount.drive.can_recycle_tree(),
            shared: mount.shared.clone(),
            cache: mount.cache.clone(),
            drive: mount.drive.clone(),
            namespace: mount.namespace.clone(),
            index: mount.index.clone(),
            notifier: mount.notifier.clone(),
        }
    }

    pub(crate) fn listen(self, device: &str) -> Result<desktop::Server> {
        let mut ticket = None;
        desktop::listen("actions", device, move |data, stop| {
            // Never send arbitrary Graph errors, transfer URLs or paths to the desktop.
            let (action, paths): (Action, Vec<String>) = serde_json::from_slice(data)?;
            let reply = if matches!(action, Action::PrepareRecycle | Action::Recycle) {
                self.recycle(action, paths, &mut ticket, stop)
                    .unwrap_or(Report {
                        skipped: 1,
                        ..Report::default()
                    })
            } else {
                self.run(action, paths, stop)?
            };
            Ok(serde_json::to_vec(&reply)?)
        })
    }

    fn run(&self, action: Action, paths: Vec<String>, stop: &AtomicBool) -> Result<Report> {
        ensure!(
            !matches!(action, Action::PrepareRecycle | Action::Recycle),
            "Confirmation required"
        );
        ensure!(!paths.is_empty() && paths.len() <= 256, "Invalid selection");
        if let Some(shared) = &self.shared {
            ensure!(
                !paths.iter().any(|p| shared.protected(p)),
                "Shared targets are online only"
            );
        }
        let mut paths = paths
            .iter()
            .map(|p| scope::absolute(self.cache.root(), p))
            .collect::<Result<Vec<_>>>()?;
        paths.sort();
        paths.dedup();
        if self.drive.offline() && !matches!(action, Action::Unpin) {
            return Ok(Report {
                skipped: paths.len(),
                ..Report::default()
            });
        }
        if matches!(action, Action::Free) {
            return self.free(&paths, stop);
        }
        let mut report = Report::default();
        if matches!(action, Action::View) {
            ensure!(paths.len() == 1, "Select one item");
            let path = &paths[0];
            // A conflict can be compared with the current online occupant.
            if !self.cache.local_only(path)? {
                report.url = self
                    .drive
                    .item_url(self.cache.relative(path)?)
                    .ok()
                    .filter(|url| crate::online::browser_url(url));
            }
            report.done = usize::from(report.url.is_some());
            report.skipped = 1 - report.done;
            return Ok(report);
        }
        for path in paths {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            let applied = if self.cache.local_only(&path)? {
                false
            } else if matches!(action, Action::Unpin) {
                // Serialize removal with the final check of a staged refresh.
                let _names = self.namespace.write();
                self.cache.remove_pin(&path).is_ok()
            } else {
                match self.pin(&path, None, stop) {
                    Ok(pin::Outcome::Complete) => true,
                    Ok(pin::Outcome::Running) => {
                        report.running += 1;
                        continue;
                    }
                    Ok(pin::Outcome::Busy) => {
                        report.busy += 1;
                        continue;
                    }
                    Err(_) => false,
                }
            };
            if applied {
                report.done += 1;
            } else {
                report.skipped += 1;
            }
        }
        Ok(report)
    }

    // Never hold the namespace, listing, inode or SQLite lock across Graph.
    // A concurrent listing refresh or rename wins over a late pin response.
    fn list(&self, dir: &str, start: Instant, stop: &AtomicBool) -> Result<Listing> {
        self.fetch(dir, start, stop, Fetch::Desktop)
    }

    pub(super) fn fetch(
        &self,
        dir: &str,
        start: Instant,
        stop: &AtomicBool,
        source: Fetch<'_>,
    ) -> Result<Listing> {
        ensure!(!stop.load(Ordering::Acquire), "Stopping");
        let explicit = self
            .browse
            .as_ref()
            .filter(|_| matches!(source, Fetch::Desktop | Fetch::Rmdir(..)));
        let _foreground = explicit.map(|q| q.foreground());
        let (node, stamp, generation, previous, flight) = {
            let _names = self.namespace.read();
            let relative = self.cache.relative(dir)?;
            ensure!(
                !self.cache.local_only(dir)?
                    && !self.cache.pending_folder(dir)?
                    && !self.shared.as_ref().is_some_and(|s| s.protected(relative)),
                "Unavailable"
            );
            let node = self.index.lock().register(dir.into());
            let generation = node.invalidations.load(Ordering::Relaxed);
            if let Fetch::Background(old, version)
            | Fetch::Prefetch(old, version, _)
            | Fetch::Rmdir(old, version) = source
            {
                ensure!(
                    Arc::ptr_eq(old, &node) && generation == version,
                    "Folder changed"
                );
            }
            let cached = node
                .listing
                .try_lock_for(Duration::from_millis(50))
                .context(ListingBusy)?;
            // Only the mount root needs its children returned for expansion.
            // Leave existing rows (including invalidated ones) to normal refresh.
            let mut folder_id = None;
            if matches!(source, Fetch::Prefetch(..)) && dir != self.cache.root() {
                if cached.is_some() {
                    return Ok(Listing::new());
                }
                if self
                    .cache
                    .lookup
                    .lock()
                    .prepare_cached("SELECT 1 FROM directories WHERE path = ?")?
                    .exists([dir])?
                {
                    return Ok(Listing::new());
                }
                // An ordinary folder may have become a shortcut while
                // unmounted. Only expand verified ordinary members.
                let (parent, name) = split(dir);
                let parent = self
                    .index
                    .lock()
                    .paths
                    .get(parent)
                    .cloned()
                    .context("Parent missing")?;
                // Parent-first operations may already be waiting for this
                // child lock; skip speculative work rather than blocking.
                folder_id = parent.listing.try_lock().and_then(|listing| {
                    let (Some(stamp), items) = listing.as_ref()? else {
                        return None;
                    };
                    if stamp.elapsed() >= self.prefetch_ttl
                        || parent.verified_generation.load(Ordering::Acquire)
                            != parent.invalidations.load(Ordering::Relaxed)
                    {
                        return None;
                    }
                    let item = items.get(name).filter(|item| item.folder)?;
                    Some(item.version.as_ref()?.id.clone())
                });
                if folder_id.is_none() {
                    return Ok(Listing::new());
                }
            }
            if let Some((Some(when), listing)) = cached.as_ref()
                && *when >= start
            {
                return Ok(listing.clone());
            }
            let stamp = cached.as_ref().and_then(|p| p.0);
            if let Some(queue) = explicit {
                queue.supersede(&node);
            }
            let previous = self.cache.snapshot(dir)?;
            if matches!(source, Fetch::Background(..)) {
                ensure!(
                    previous.as_ref().is_some_and(|(checked, _)| *checked >= -1),
                    "No reusable listing"
                );
            }
            let flight = if let Fetch::Prefetch(_, _, queue) = source {
                ensure!(
                    previous.is_none() || dir == self.cache.root(),
                    "Listing changed"
                );
                Some((queue, queue.begin(&node, generation), folder_id))
            } else {
                None
            };
            drop(cached);
            (node, stamp, generation, previous, flight)
        };
        let relative = self.cache.relative(dir)?;
        let fetched = if let Some((queue, sender, folder_id)) = flight {
            let cancelled = std::cell::Cell::new(false);
            let page = self.drive.prefetch_listing(relative, &|| {
                let allow = queue.allow_page(&node, generation);
                cancelled.set(!allow);
                allow
            });
            if let Err(err) = page {
                // Only cancellation should make a joining reader retry.
                // Preserve Retry-After for the background scheduler too.
                if cancelled.get() {
                    return Err(err);
                }
                let delay = err.downcast_ref::<crate::drive::RetryAfter>().map(|r| r.0);
                let _ = sender.send(Err(err));
                if let Some(delay) = delay {
                    return Err(anyhow::anyhow!("Prefetch throttled")
                        .context(crate::drive::RetryAfter(delay)));
                }
                anyhow::bail!("Prefetch failed");
            }
            // Leave the complete result available until a reader or this
            // worker owns the listing lock and can publish it.
            sender
                .send(page.map(|(items, links)| (items, links, folder_id)))
                .map_err(|_| anyhow::anyhow!("Listing abandoned"))?;
            None
        } else if self.shared.is_some() {
            let (items, links) = self.drive.list_with_shortcuts(relative)?;
            Some((items, Some(links), None))
        } else {
            Some((self.drive.list(relative)?, None, None))
        };
        ensure!(!stop.load(Ordering::Acquire), "Stopping");
        let names = self.namespace.read();
        ensure!(
            self.index
                .lock()
                .paths
                .get(dir)
                .is_some_and(|n| Arc::ptr_eq(n, &node))
                && !self.cache.local_only(dir)?
                && !self.cache.pending_folder(dir)?
                && !self.shared.as_ref().is_some_and(|s| s.protected(relative)),
            "Folder changed"
        );
        let mut cached = node
            .listing
            .try_lock_for(Duration::from_millis(50))
            .context(ListingBusy)?;
        ensure!(
            node.invalidations.load(Ordering::Relaxed) == generation,
            "Folder changed"
        );
        let (listing, links, folder_id) = if let Fetch::Prefetch(_, _, queue) = source
            && fetched.is_none()
        {
            // A lookup that joined the flight may have populated the root
            // without a readdir. Expand from its current listing.
            if previous.is_none()
                && let Some((_, items)) = cached.as_ref()
            {
                return Ok(items.clone());
            }
            let (items, links, id) = queue.join(&node).context("Listing unavailable")??;
            (items, self.shared.is_some().then_some(links), id)
        } else {
            fetched.context("Listing unavailable")?
        };
        ensure!(self.cache.snapshot(dir)? == previous, "Listing changed");
        if cached.as_ref().and_then(|p| p.0) != stamp {
            // A first lookup can load the same saved root into memory while
            // its verification is running. It did not fetch a newer listing.
            let (when, items) = cached.as_ref().context("Listing changed")?;
            let (_, bytes) = previous.as_ref().context("Listing changed")?;
            ensure!(
                matches!(source, Fetch::Prefetch(..))
                    && stamp.is_none()
                    && dir == self.cache.root()
                    && when.is_some_and(|t| t < start)
                    && serde_json::from_slice::<Listing>(bytes)? == *items,
                "Listing changed"
            );
        }
        let mut changed = cached.as_ref().is_none_or(|p| p.1 != listing);
        let mut detached = self.cache.store_verified_listing(
            dir,
            &listing,
            links.as_ref(),
            folder_id.as_deref(),
        )?;
        if !self.cache.use_listing_ids {
            detached.extend(self.cache.observe_folders(dir, &listing));
        }
        Index::forget(&self.index, &self.cache, self.shared.as_deref(), &detached);
        if let (Some(shared), Some(links)) = (&self.shared, &links) {
            let before = shared.revision.load(Ordering::Acquire);
            shared.publish(&self.cache, dir, &listing, links)?;
            changed |= shared.revision.load(Ordering::Acquire) != before;
        }
        *cached = Some((Some(Instant::now()), listing.clone()));
        node.verified_generation
            .store(generation, Ordering::Release);
        drop(cached);
        drop(names);
        // Linux holds the victim directory's inode lock until rmdir replies.
        // An INVAL_ENTRY for a child would wait on our own request and also
        // stall unrelated delta and listing workers behind that lock. Let
        // the syscall and normal short entry TTL handle this foreground probe.
        if changed
            && !matches!(source, Fetch::Rmdir(..))
            && let Some(notify) = self.notifier.get()
        {
            let children: Vec<_> = self
                .index
                .lock()
                .paths
                .values()
                .filter(|n| split(&n.path).0 == dir && n.path != dir)
                .cloned()
                .collect();
            for child in children {
                let _ = notify.inval_entry(node.ino, std::ffi::OsStr::new(split(&child.path).1));
                let _ = notify.inval_inode(child.ino, -1, 0);
            }
            let _ = notify.inval_inode(node.ino, -1, 0);
        }
        event!(
            "directory background refresh entries={} changed={changed}",
            listing.len()
        );
        Ok(listing)
    }

    fn pin_file(&self, path: &str, item: &Item, stop: &AtomicBool, refresh: bool) -> Result<()> {
        let mut staged = None;
        loop {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            {
                // Parallel downloads in the same directory must not cause
                // each other's nonblocking listing checks to fail. FUSE
                // requests never acquire this lock, nor do network reads.
                let _publish = self.cache.pin_publish.lock();
                let _names = self.namespace.read();
                if refresh && !self.cache.covered_by_pin(path)? {
                    return Ok(());
                }
                if !refresh
                    && let Some(row) = self.cache.pin_progress.lock().as_ref().map(|p| p.row)
                {
                    ensure!(
                        self.cache
                            .lookup
                            .lock()
                            .prepare_cached("SELECT 1 FROM pins WHERE rowid=?")?
                            .exists([row])?,
                        "Pin removed"
                    );
                }
                self.cache.require_parent(path)?;
                let (dir, name) = split(path);
                let (node, parent) = {
                    let mut index = self.index.lock();
                    (index.register(path.into()), index.register(dir.into()))
                };
                let live = node.live.try_lock().context("Busy")?;
                ensure!(live.is_none() && !self.cache.local_only(path)?, "In use");
                self.cache.require_clean(path)?;
                let listing = parent.listing.try_lock().context("Listing busy")?;
                // A delta may have cleared memory while a file was in flight.
                // Accept only a current snapshot with the same ID, tag and size.
                let disk = if listing.is_none() {
                    self.cache.refresh_listing(dir)?
                } else {
                    None
                };
                ensure!(
                    listing
                        .as_ref()
                        .map(|(_, l)| l)
                        .or(disk.as_ref())
                        .and_then(|l| l.get(name))
                        .is_some_and(|i| !i.folder
                            && i.version == item.version
                            && i.size == item.size),
                    "File changed during pin"
                );
                if self.cache.cached(path, Some(item), false)?.is_some() {
                    return self.cache.release_handle(path);
                }
                if let Some((tmp, _downloading)) = staged.take() {
                    self.cache.install(path, Some(item), false, tmp)?;
                    return self.cache.release_handle(path);
                }
            }
            let downloading = self.cache.downloads.start(path);
            staged = Some((
                self.cache.stage(&*self.drive, path, Some(item), false)?,
                downloading,
            ));
        }
    }

    fn free(&self, paths: &[String], stop: &AtomicBool) -> Result<Report> {
        let mut report = Report::default();
        let mut groups = BTreeMap::<String, Vec<String>>::new();
        for path in self.cache.space_candidates(paths)? {
            if self.cache.local_only(&path)? || self.cache.require_clean(&path).is_err() {
                report.skipped += 1;
                continue;
            }
            groups.entry(split(&path).0.into()).or_default().push(path);
        }
        for (dir, files) in groups {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            // One fresh backend listing per parent, never the TTL cache.
            // The older snapshot only supplies sizes missing from legacy ranges.
            let prior = self.cache.directory(&dir, Duration::MAX)?;
            let Ok(current) = self.drive.list(self.cache.relative(&dir)?) else {
                report.skipped += files.len();
                continue;
            };
            for path in files {
                ensure!(!stop.load(Ordering::Acquire), "Stopping");
                let name = split(&path).1;
                let release = || -> Result<u64> {
                    let remote = current.get(name).context("Missing online")?;
                    let previous = prior.as_ref().and_then(|(_, listing)| listing.get(name));
                    let _names = self.namespace.read();
                    let node = self.index.lock().register(path.clone());
                    let live = node.live.try_lock().context("Busy")?;
                    ensure!(live.is_none(), "Open file");
                    self.cache.free_verified(&path, remote, previous)
                };
                match release() {
                    Ok(bytes) => {
                        report.bytes += bytes;
                        report.done += 1;
                    }
                    Err(_) => report.skipped += 1,
                }
            }
        }
        event!(
            "free space verified={} skipped={} bytes={}",
            report.done,
            report.skipped,
            report.bytes
        );
        Ok(report)
    }
}
