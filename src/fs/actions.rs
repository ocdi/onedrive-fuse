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

mod refresh;
pub(super) use refresh::Refresh;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Pin,
    Unpin,
    Free,
    View,
}

#[derive(Default, Serialize)]
struct Report {
    done: usize,
    skipped: usize,
    bytes: u64,
    url: Option<String>,
}

pub(crate) struct Actions {
    shared: Option<Arc<super::shared::Shared>>,
    cache: Arc<Cache>,
    drive: Arc<dyn Drive>,
    namespace: Arc<RwLock<()>>,
    index: Arc<Mutex<Index>>,
}

impl Actions {
    pub(crate) fn new(mount: &Mount) -> Self {
        Self {
            shared: mount.shared.clone(),
            cache: mount.cache.clone(),
            drive: mount.drive.clone(),
            namespace: mount.namespace.clone(),
            index: mount.index.clone(),
        }
    }

    pub(crate) fn listen(self, device: &str) -> Result<desktop::Server> {
        desktop::listen("actions", device, move |data, stop| {
            // Never send arbitrary Graph errors, transfer URLs or paths to the desktop.
            let (action, paths): (Action, Vec<String>) = serde_json::from_slice(data)?;
            let reply = self.run(action, paths, stop)?;
            Ok(serde_json::to_vec(&reply)?)
        })
    }

    fn run(&self, action: Action, paths: Vec<String>, stop: &AtomicBool) -> Result<Report> {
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
        let start = Instant::now();
        for path in paths {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            let relative = self.cache.relative(&path)?;
            let applied = if self.cache.local_only(&path)? {
                false
            } else if matches!(action, Action::Unpin) {
                // Serialize removal with the final check of a staged refresh.
                let _names = self.namespace.write();
                self.cache.remove_pin(&path).is_ok()
            } else {
                self.cache
                    .require_clean(&path)
                    .and_then(|_| {
                        self.cache.pin_tree(
                            relative,
                            |dir| self.list(dir, start, stop),
                            |_, _, path, item| self.pin_file(path, item, stop, false),
                        )
                    })
                    .is_ok()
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
        ensure!(!stop.load(Ordering::Acquire), "Stopping");
        let (node, stamp, generation) = {
            let _names = self.namespace.read();
            ensure!(
                !self.cache.local_only(dir)? && !self.cache.pending_folder(dir)?,
                "Unavailable"
            );
            let node = self.index.lock().register(dir.into());
            let cached = node.listing.try_lock().context("Listing busy")?;
            if let Some((when, listing)) = cached.as_ref()
                && *when >= start
            {
                return Ok(listing.clone());
            }
            let stamp = cached.as_ref().map(|p| p.0);
            drop(cached);
            let generation = node.invalidations.load(Ordering::Relaxed);
            (node, stamp, generation)
        };
        let previous = self.cache.snapshot(dir)?;
        let listing = self.drive.list(self.cache.relative(dir)?)?;
        let _names = self.namespace.read();
        ensure!(
            self.index
                .lock()
                .paths
                .get(dir)
                .is_some_and(|n| Arc::ptr_eq(n, &node))
                && !self.cache.local_only(dir)?
                && !self.cache.pending_folder(dir)?,
            "Folder changed"
        );
        let mut cached = node.listing.try_lock().context("Listing busy")?;
        ensure!(
            node.invalidations.load(Ordering::Relaxed) == generation
                && cached.as_ref().map(|p| p.0) == stamp
                && self.cache.snapshot(dir)? == previous,
            "Listing changed"
        );
        self.cache.store_directory(dir, &listing)?;
        // A pin traversal lists only ordinary items. The next foreground
        // lookup must rediscover shortcuts before publishing the directory.
        *cached = self
            .shared
            .is_none()
            .then(|| (Instant::now(), listing.clone()));
        Ok(listing)
    }

    fn pin_file(&self, path: &str, item: &Item, stop: &AtomicBool, refresh: bool) -> Result<()> {
        let mut staged = None;
        loop {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            {
                let _names = self.namespace.read();
                if refresh && !self.cache.covered_by_pin(path)? {
                    return Ok(());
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
                // On remount a current snapshot may exist only on disk.
                let disk = if refresh && listing.is_none() {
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
                if let Some(tmp) = staged.take() {
                    self.cache.install(path, Some(item), false, tmp)?;
                    return self.cache.release_handle(path);
                }
            }
            self.cache.download_capacity(item.size)?;
            staged = Some(self.cache.stage(&*self.drive, path, Some(item), false)?);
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
