//! Nautilus actions and automatic refresh of completed offline pins.
//! Only the mounted client can publish downloads
//! and release cached data safely while opens and write-back are in flight.
use super::{Index, Mount};
use crate::{
    cache::Cache,
    desktop,
    drive::{Drive, Item, Listing, Version, split},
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

#[derive(Clone, Copy, PartialEq)]
enum Download {
    Pin,
    Refresh,
    Cached,
}

pub(super) enum Fetch<'a> {
    Desktop,
    PinFolder(&'a str),
    Background(&'a Arc<super::Node>, u64),
    AfterUnlink(&'a Arc<super::Node>, u64),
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
    ExcludeIndex,
    RemoveExclusion,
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
    folder_indexing: Option<std::sync::mpsc::Sender<(String, bool)>>,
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

#[test]
fn free_skips_replaced_folder_and_repopulated_descendants() -> Result<()> {
    use crate::drive::Local;
    use std::fs;
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    let tree = drive.0.join("tree");
    fs::create_dir_all(tree.join("sub"))?;
    let mount = Mount::new(
        Box::new(Local(drive.0.clone())),
        Cache::open(&tmp.path().join("state"), 1024)?,
        false,
        Duration::from_secs(60),
    )?;
    let actions = Actions::new(&mount);
    let stop = AtomicBool::new(false);
    let paths = [String::from("/tree")];
    let file = "/tree/sub/file";
    let snapshot = |text: &str| -> Result<_> {
        fs::write(tree.join("sub/file"), text)?;
        let listing = drive.list("/tree/sub")?;
        mount
            .cache
            .acquire(&drive, file, Some(&listing["file"]), false, false)?;
        mount.cache.release(file)?;
        let candidates = mount.cache.space_candidates(&paths)?;
        assert_eq!(candidates[file], listing["file"].version);
        Ok(candidates)
    };
    let original = snapshot("original")?;
    let id = drive.list("/")?["tree"]
        .version
        .as_ref()
        .unwrap()
        .id
        .clone();
    let expected = BTreeMap::from([(paths[0].clone(), (id.clone(), true))]);
    let verified = BTreeMap::from([(paths[0].clone(), id)]);
    // The root was verified, then a normal read cached a replacement.
    fs::rename(&tree, drive.0.join("old"))?;
    fs::create_dir_all(tree.join("sub"))?;
    let replacement = snapshot("replacement")?;
    let report = actions.release_candidates(original, &expected, verified.clone(), &stop)?;
    assert_eq!((report.done, report.skipped), (0, 1));
    // Even a matching file version cannot authorize a different root.
    let report = actions.release_candidates(replacement.clone(), &expected, verified, &stop)?;
    assert_eq!((report.done, report.skipped), (0, 1));
    assert_eq!(mount.cache.space_candidates(&paths)?, replacement);
    let new_id = drive.list("/")?["tree"]
        .version
        .as_ref()
        .unwrap()
        .id
        .clone();
    let expected = BTreeMap::from([(paths[0].clone(), (new_id.clone(), true))]);
    let verified = BTreeMap::from([(paths[0].clone(), new_id)]);
    let latest = snapshot("changed again")?;
    let report = actions.release_candidates(replacement, &expected, verified, &stop)?;
    assert_eq!((report.done, report.skipped), (0, 1));
    assert_eq!(mount.cache.space_candidates(&paths)?, latest);
    assert_eq!(actions.free(&paths, &expected, &stop)?.done, 1);
    Ok(())
}

impl Actions {
    pub(crate) fn new(mount: &Mount) -> Self {
        Self {
            folder_indexing: mount
                .folder_indexing
                .clone()
                .filter(|_| !mount.ttl.is_zero()),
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
        if matches!(action, Action::ExcludeIndex | Action::RemoveExclusion) {
            ensure!(paths.len() == 1, "Select one folder");
            let path = &paths[0];
            let added = matches!(action, Action::ExcludeIndex);
            let changed = self.search_rule(path, expected.get(path), added)?;
            return Ok(Report {
                done: usize::from(changed),
                skipped: usize::from(!changed),
                ..Report::default()
            });
        }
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

    fn search_rule(&self, path: &str, target: Option<&Target>, add: bool) -> Result<bool> {
        let Some(updates) = &self.folder_indexing else {
            return Ok(false);
        };
        let _names = self.namespace.read();
        let root = self.cache.root();
        if path == root || self.cache.local_only(path)? {
            return Ok(false);
        }
        let relative = self.cache.relative(path)?;
        let (parent, name) = split(path);
        let mut db = self.cache.db.lock();
        let tx = db.transaction()?;
        // Recheck the cached folder in the same transaction as the local rule.
        // A menu request must never fetch content or mutate the pin journal.
        if !tx
            .prepare_cached(
                "SELECT 1 FROM members m JOIN directories d ON d.path=m.parent
             WHERE m.parent=?1 AND m.name=?2 AND m.folder=1 AND (?3 IS NULL OR m.id=?3)
             AND (d.checked>=0 OR (d.checked=-1 AND ?4))",
            )?
            .exists(rusqlite::params![
                parent,
                name,
                target.map(|t| &t.0),
                self.drive.offline()
            ])?
        {
            return Ok(false);
        }
        let changed = if add {
            tx.execute(
                "INSERT OR IGNORE INTO search_exclusions(root,path)
                 SELECT ?1,?2 WHERE NOT EXISTS(SELECT 1 FROM search_exclusions
                 WHERE root=?1 AND instr(?2,path||'/')=1)",
                [root, path],
            )?
        } else {
            tx.execute(
                "DELETE FROM search_exclusions WHERE root=? AND path=?",
                [root, path],
            )?
        };
        tx.commit()?;
        if changed != 0 {
            let _ = updates.send((relative.to_owned(), add));
        }
        Ok(changed != 0)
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
        let explicit = self.browse.as_ref().filter(|_| {
            matches!(
                source,
                Fetch::Desktop | Fetch::PinFolder(_) | Fetch::Rmdir(..)
            )
        });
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
            | Fetch::AfterUnlink(old, version)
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
            let mut member = None;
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
                member = parent.listing.try_lock().and_then(|listing| {
                    let (Some(stamp), items) = listing.as_ref()? else {
                        return None;
                    };
                    if stamp.elapsed() >= self.prefetch_ttl
                        || *node.rejected_parent.lock() == Some(*stamp)
                        || parent.verified_generation.load(Ordering::Acquire)
                            != parent.invalidations.load(Ordering::Relaxed)
                    {
                        return None;
                    }
                    let item = items.get(name).filter(|item| item.folder)?;
                    Some((item.version.as_ref()?.id.clone(), *stamp))
                });
                if member.is_none() {
                    return Ok(Listing::new());
                }
            }
            if let Some((Some(when), listing)) = cached.as_ref()
                && *when >= start
                && !matches!(source, Fetch::PinFolder(_))
            {
                return Ok(listing.clone());
            }
            let stamp = cached.as_ref().and_then(|p| p.0);
            if let Some(queue) = explicit {
                queue.supersede(&node);
            }
            let previous = self.cache.snapshot(dir)?;
            if matches!(source, Fetch::Background(..) | Fetch::AfterUnlink(..)) {
                // Synchronous unlink deliberately sets checked=-2. Rebuild
                // that parent without making its old entries browsable.
                ensure!(
                    previous.as_ref().is_some_and(|(checked, _)| {
                        *checked >= -1
                            || (*checked == -2 && matches!(source, Fetch::AfterUnlink(..)))
                    }),
                    "No reusable listing"
                );
            }
            let flight = if let Fetch::Prefetch(_, _, queue) = source {
                ensure!(
                    previous.is_none() || dir == self.cache.root(),
                    "Listing changed"
                );
                Some((queue, queue.begin(&node, generation), member))
            } else {
                None
            };
            drop(cached);
            (node, stamp, generation, previous, flight)
        };
        let relative = self.cache.relative(dir)?;
        let fetched = if let Some((queue, sender, member)) = flight {
            let folder_id = member.as_ref().map(|(id, _)| id.as_str());
            let cancelled = std::cell::Cell::new(false);
            let allow = || {
                let allow = queue.allow_page(&node, generation);
                cancelled.set(!allow);
                allow
            };
            // Enumerate by ID, then confirm the path still names that folder
            // before handing the response to either publisher.
            let page = self
                .drive
                .prefetch_listing(relative, folder_id, &allow)
                .and_then(|page| {
                    if let Some(id) = folder_id {
                        ensure!(allow(), "Prefetch deferred");
                        self.drive.verify_folder_id(relative, id)?;
                    }
                    Ok(page)
                });
            if let Err(err) = page {
                // Drop the sender on an obsolete ID. The joining reader
                // resolves the current path, without accepting the old page.
                let delay = err.downcast_ref::<crate::drive::RetryAfter>().map(|r| r.0);
                if cancelled.get() {
                    return Err(err);
                }
                if let Some((_, parent_stamp)) = member
                    && delay.is_none()
                    && (err.is::<crate::drive::FolderChanged>()
                        || err
                            .downcast_ref::<std::io::Error>()
                            .and_then(|e| e.raw_os_error())
                            == Some(libc::ENOENT))
                {
                    *node.rejected_parent.lock() = Some(parent_stamp);
                    return Err(err);
                }
                let local = err.is::<crate::drive::ListingBackoff>();
                let interrupted = crate::drive::interrupted(&err);
                let _ = sender.send(Err(err));
                if let Some(delay) = delay {
                    if local {
                        return Err(anyhow::anyhow!("Prefetch deferred")
                            .context(crate::drive::ListingBackoff(delay)));
                    }
                    return Err(anyhow::anyhow!("Prefetch throttled")
                        .context(crate::drive::RetryAfter(delay)));
                }
                if interrupted {
                    return Err(crate::drive::error(libc::ENETDOWN));
                }
                anyhow::bail!("Prefetch failed");
            }
            // Leave the complete result available until a reader or this
            // worker owns the listing lock and can publish it.
            sender
                .send(page.map(|(items, links)| (items, links, member.map(|(id, _)| id))))
                .map_err(|_| anyhow::anyhow!("Listing abandoned"))?;
            None
        } else {
            // A refresh may span hundreds of Graph pages. Once disconnected,
            // finish the current request without fetching the remaining pages.
            let folder_id = match source {
                Fetch::PinFolder(id) => Some(id),
                _ => None,
            };
            let allow = || !stop.load(Ordering::Acquire);
            let (items, links) = self.drive.prefetch_listing(relative, folder_id, &allow)?;
            if let Some(id) = folder_id {
                ensure!(allow(), "Stopping");
                self.drive.verify_folder_id(relative, id)?;
            }
            Some((items, self.shared.is_some().then_some(links), None))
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
            let (items, links, id) = queue.collect(&node).context("Listing unavailable")??;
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

    fn pin_file(&self, path: &str, item: &Item, stop: &AtomicBool, mode: Download) -> Result<()> {
        // Staged updates can outlive the worker while a reader holds the
        // previous revision. Count them together against the fixed limit.
        let budget = if mode == Download::Cached {
            // A different file's update can evict a reader's old extents
            // just as easily as replacing the open file itself. Check before
            // counting this transfer against eviction or reserving space.
            if self.cache.range_readers.active()
                && (self.cache.download_headroom()? < item.size.div_ceil(4096).max(1) * 4096
                    || (self.cache.limit != i64::MAX as u64
                        && self
                            .cache
                            .disposable_bytes()?
                            .saturating_add(self.cache.staged_updates.load(Ordering::Relaxed))
                            .saturating_add(item.size)
                            > self.cache.limit))
            {
                let node = self.index.lock().paths.get(path).cloned();
                if let Some(node) = node {
                    let mut live = node.live.try_lock().context(ListingBusy)?;
                    if let Some(reader) = live.as_mut()
                        && reader.watch.is_some()
                    {
                        reader.refresh_on_close = true;
                    }
                }
                return Ok(());
            }
            let bytes = &self.cache.staged_updates;
            if bytes
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(item.size)
                        .filter(|total| *total <= self.cache.limit)
                })
                .is_err()
            {
                return Ok(());
            }
            Some(bytes.clone())
        } else {
            None
        };
        let fetch = Arc::new(super::PinFetch {
            path: path.into(),
            item: item.clone(),
            staged: Mutex::new(None),
            budget: Mutex::new(budget),
            failure: Mutex::default(),
        });
        let mut downloading = None;
        loop {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            let mut staged;
            {
                // Parallel downloads in the same directory must not cause
                // each other's nonblocking listing checks to fail. FUSE
                // requests never acquire this lock, nor do network reads.
                let _publish = self.cache.pin_publish.lock();
                let _names = self.namespace.read();
                if mode == Download::Refresh && !self.cache.covered_by_pin(path)? {
                    return Ok(());
                }
                if mode == Download::Pin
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
                let mut live = node.live.try_lock().context(ListingBusy)?;
                ensure!(!self.cache.local_only(path)?, "Local only");
                if let Some(reader) = live.as_mut() {
                    ensure!(
                        mode == Download::Cached
                            && !reader.writer
                            && !reader.dirty
                            && reader.watch.is_some(),
                        "In use"
                    );
                    if (downloading.is_none()
                        && reader
                            .watch
                            .as_ref()
                            .is_some_and(|w| Some(&w.version) == item.version.as_ref()))
                        || reader.next_copy.as_ref().is_some_and(|copy| {
                            copy.item.version == item.version && copy.staged.lock().is_some()
                        })
                    {
                        return Ok(());
                    }
                }
                self.cache.require_clean(path)?;
                let listing = parent.listing.try_lock().context(ListingBusy)?;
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
                if live.is_none() && self.cache.cached(path, Some(item), false)?.is_some() {
                    return self.cache.release_handle(path);
                }
                if downloading.is_some() {
                    if let Some(reader) = live.as_mut() {
                        // A joining reader may already have installed it.
                        if fetch.staged.lock().is_some() {
                            reader.next_copy = Some(fetch);
                        }
                        return Ok(());
                    }
                    let tmp = fetch.staged.lock().take().context("Download claimed")?;
                    self.cache.install(path, Some(item), false, tmp)?;
                    self.cache.release_handle(path)?;
                    if mode == Download::Cached {
                        self.pin_queue.refreshed(path, item);
                        break;
                    }
                    return Ok(());
                }
                staged = fetch.staged.lock();
                if mode != Download::Pin {
                    *node.refresh.lock() = Arc::downgrade(&fetch);
                }
            }
            downloading = Some(self.cache.downloads.start(path));
            *staged = Some(
                self.cache
                    .stage_checked(
                        &*self.drive,
                        path,
                        Some(item),
                        false,
                        if mode == Download::Cached {
                            crate::cache::Admission::SpareSpace
                        } else {
                            crate::cache::Admission::Download
                        },
                        &|| Ok(()),
                    )
                    .inspect_err(|err| {
                        if err
                            .downcast_ref::<std::io::Error>()
                            .and_then(std::io::Error::raw_os_error)
                            == Some(libc::ECANCELED)
                        {
                            *fetch.failure.lock() = Some(super::FetchFailure::Cancelled);
                        }
                    })
                    .inspect_err(|err| {
                        if Cache::allocation_failed(err) || err.is::<crate::cache::DownloadLimit>()
                        {
                            *fetch.failure.lock() = Some(super::FetchFailure::Space);
                        } else if let Some(delay) = err.downcast_ref::<crate::drive::RetryAfter>() {
                            *fetch.failure.lock() = Instant::now()
                                .checked_add(delay.0)
                                .map(super::FetchFailure::Throttled);
                        }
                    })?,
            );
            if mode == Download::Cached {
                self.cache.track_update(fetch.clone());
            }
        }
        // Only an installed update needs eviction. Skips under disk
        // pressure must leave the open reader's ranges alone.
        drop(fetch);
        self.cache.evict_after_update(true)
    }

    fn free(
        &self,
        paths: &[String],
        expected: &BTreeMap<String, Target>,
        stop: &AtomicBool,
    ) -> Result<Report> {
        let mut folders = BTreeMap::new();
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
            folders.insert(path.clone(), id.clone());
        }
        self.release_candidates(candidates, expected, folders, stop)
    }

    fn release_candidates(
        &self,
        candidates: BTreeMap<String, Option<Version>>,
        expected: &BTreeMap<String, Target>,
        mut folders: BTreeMap<String, String>,
        stop: &AtomicBool,
    ) -> Result<Report> {
        let mut report = Report::default();
        let mut groups = BTreeMap::<String, Vec<(String, Version)>>::new();
        for (path, version) in candidates {
            let Some(version) = version else {
                report.skipped += 1;
                continue;
            };
            if self.cache.local_only(&path)? || self.cache.require_clean(&path).is_err() {
                report.skipped += 1;
                continue;
            }
            let dir = split(&path).0;
            if !expected.is_empty() && !expected.contains_key(&path) {
                // Include intermediate directories even if only a grandchild
                // is cached. Sorted paths visit every parent before its children.
                let mut ancestor = dir;
                while ancestor != "/" && !folders.contains_key(ancestor) {
                    ancestor = split(ancestor).0;
                }
                if !folders.contains_key(ancestor) {
                    continue;
                }
                let mut parent = dir;
                while parent != ancestor {
                    parent = split(parent).0;
                    groups.entry(parent.into()).or_default();
                }
            }
            groups.entry(dir.into()).or_default().push((path, version));
        }
        while let Some((dir, files)) = groups.pop_first() {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            // One fresh backend listing per parent, never the TTL cache.
            // The older snapshot only supplies sizes missing from legacy ranges.
            let prior = self.cache.directory(&dir, Duration::MAX)?;
            let relative = self.cache.relative(&dir)?;
            let listing = if let Some(id) = folders.get(&dir) {
                self.drive
                    .list_folder_id(relative, id)
                    .and_then(|(items, _)| {
                        self.drive.verify_folder_id(relative, id)?;
                        Ok(items)
                    })
            } else if expected.is_empty()
                || (!files.is_empty() && files.iter().all(|(path, _)| expected.contains_key(path)))
            {
                self.drive.list(relative)
            } else {
                // Never fall back to a path lookup for an unverified subtree.
                report.skipped += files.len();
                continue;
            };
            let Ok(current) = listing else {
                report.skipped += files.len();
                continue;
            };
            if folders.contains_key(&dir) {
                for (name, item) in &current {
                    if item.folder
                        && let Some(v) = &item.version
                    {
                        let child = format!("{dir}/{name}");
                        if groups.contains_key(&child) {
                            folders.entry(child).or_insert_with(|| v.id.clone());
                        }
                    }
                }
            }
            for (path, version) in files {
                ensure!(!stop.load(Ordering::Acquire), "Stopping");
                let name = split(&path).1;
                let release = || -> Result<u64> {
                    let remote = current.get(name).context("Missing online")?;
                    ensure!(
                        remote.version.as_ref() == Some(&version),
                        "Cache candidate changed"
                    );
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
                    let bytes = self.cache.free_verified(&path, remote, previous)?;
                    self.pin_queue.forget(&path);
                    Ok(bytes)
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
