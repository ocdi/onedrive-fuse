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
    PinFolder(&'a str),
    Background(&'a Arc<super::Node>, u64),
    Rmdir(&'a Arc<super::Node>, u64),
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

type Target = (String, bool);

#[derive(Deserialize)]
#[serde(untagged)]
enum Request {
    Legacy(Action, Vec<String>),
    Checked(Action, Vec<String>, Vec<Target>),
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
            let (action, paths, targets) = match serde_json::from_slice(data)? {
                Request::Legacy(action, paths) => (action, paths, None),
                Request::Checked(action, paths, targets) => {
                    ensure!(
                        paths.len() == targets.len()
                            && !matches!(action, Action::PrepareRecycle | Action::Recycle),
                        "Invalid selection"
                    );
                    (action, paths, Some(targets))
                }
            };
            let reply = if matches!(action, Action::PrepareRecycle | Action::Recycle) {
                self.recycle(action, paths, &mut ticket, stop)
                    .unwrap_or(Report {
                        skipped: 1,
                        ..Report::default()
                    })
            } else {
                self.run(action, paths, targets, stop)?
            };
            Ok(serde_json::to_vec(&reply)?)
        })
    }

    fn run(
        &self,
        action: Action,
        paths: Vec<String>,
        targets: Option<Vec<Target>>,
        stop: &AtomicBool,
    ) -> Result<Report> {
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
        // An action may have waited in the socket queue behind a long pin.
        // Validate the selected identities at execution, independent of
        // unrelated revisions in the same drive.
        let mut expected = BTreeMap::new();
        if let Some(targets) = targets {
            let db = self.cache.lookup.lock();
            let mut check = db.prepare_cached(
                "SELECT 1 FROM members m JOIN directories d ON d.path=m.parent
                 WHERE m.parent=? AND m.name=? AND m.id=? AND m.folder=?
                 AND (d.checked>=0 OR (d.checked=-1 AND ?))",
            )?;
            for (path, target) in paths.iter().zip(targets) {
                let (parent, name) = split(path);
                ensure!(
                    !target.0.is_empty()
                        && check.exists(rusqlite::params![
                            parent,
                            name,
                            target.0,
                            target.1,
                            self.drive.offline()
                        ])?,
                    "Selection changed"
                );
                expected.insert(path.clone(), target);
            }
        }
        paths.sort();
        paths.dedup();
        if self.drive.offline() && !matches!(action, Action::Unpin) {
            return Ok(Report {
                skipped: paths.len(),
                ..Report::default()
            });
        }
        if matches!(action, Action::Free) {
            return self.free(&paths, &expected, stop);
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
                match expected.get(&path) {
                    Some((id, folder)) => self
                        .cache
                        .remove_selected_pin(&path, id, *folder, self.drive.offline())
                        .is_ok(),
                    None => self.cache.remove_pin(&path).is_ok(),
                }
            } else {
                match self.pin_checked(&path, None, stop, expected.get(&path)) {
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
        let (node, stamp, generation, previous) = {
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
            if let Fetch::Background(old, version) | Fetch::Rmdir(old, version) = source {
                ensure!(
                    Arc::ptr_eq(old, &node) && generation == version,
                    "Folder changed"
                );
            }
            let cached = node
                .listing
                .try_lock_for(Duration::from_millis(50))
                .context("Listing busy")?;
            if let Some((Some(when), listing)) = cached.as_ref()
                && *when >= start
                && !matches!(source, Fetch::PinFolder(_))
            {
                return Ok(listing.clone());
            }
            let stamp = cached.as_ref().and_then(|p| p.0);
            let previous = self.cache.snapshot(dir)?;
            if matches!(source, Fetch::Background(..)) {
                ensure!(
                    previous.as_ref().is_some_and(|(checked, _)| *checked >= -1),
                    "No reusable listing"
                );
            }
            drop(cached);
            (node, stamp, generation, previous)
        };
        let relative = self.cache.relative(dir)?;
        let (listing, links) = if let Fetch::PinFolder(id) = source {
            let (items, links) = self.drive.list_folder_id(relative, id)?;
            self.drive.verify_folder_id(relative, id)?;
            (items, self.shared.is_some().then_some(links))
        } else if self.shared.is_some() {
            let (items, links) = self.drive.list_with_shortcuts(relative)?;
            (items, Some(links))
        } else {
            (self.drive.list(relative)?, None)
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
            .context("Listing busy")?;
        ensure!(
            node.invalidations.load(Ordering::Relaxed) == generation
                && cached.as_ref().and_then(|p| p.0) == stamp
                && self.cache.snapshot(dir)? == previous,
            "Listing changed"
        );
        let mut changed = cached.as_ref().is_none_or(|p| p.1 != listing);
        let mut detached = self.cache.store_browsed(dir, &listing, links.as_ref())?;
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

    fn free(
        &self,
        paths: &[String],
        expected: &BTreeMap<String, Target>,
        stop: &AtomicBool,
    ) -> Result<Report> {
        let mut report = Report::default();
        let mut groups = BTreeMap::<String, Vec<String>>::new();
        let candidates = self.cache.space_candidates(paths)?;
        // Verify the roots after taking the candidate snapshot. A replacement
        // folder can have clean descendants at exactly the same paths.
        let mut parents = BTreeMap::new();
        for (path, (id, folder)) in expected {
            if !folder {
                continue;
            }
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            let (parent, name) = split(path);
            if !parents.contains_key(parent) {
                parents.insert(parent, self.drive.list(self.cache.relative(parent)?)?);
            }
            ensure!(
                parents[parent].get(name).is_some_and(
                    |item| item.folder && item.version.as_ref().is_some_and(|v| v.id == *id)
                ),
                "Selection changed"
            );
        }
        for path in candidates {
            if !expected.is_empty()
                && !expected.contains_key(&path)
                && !expected.iter().any(|(root, (_, folder))| {
                    *folder && std::path::Path::new(&path).starts_with(root)
                })
            {
                continue;
            }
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
                    if let Some((id, folder)) = expected.get(&path) {
                        ensure!(
                            !folder && remote.version.as_ref().is_some_and(|v| v.id == *id),
                            "Selection changed"
                        );
                    }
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
