//! Coalesce delta invalidations before refreshing completed offline pins.
//! One downloader per mount, independent of both FUSE and the delta worker.
use super::{Actions, Cache, Download, Item, Listing, Mount};
use crate::drive::{RetryAfter, Version, split};
use anyhow::{Result, ensure};
use parking_lot::{Condvar, Mutex};
use rusqlite::{OptionalExtension, params};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const BATCH: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(300);
const RECENT: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Work {
    disconnected: bool,
    initial: bool,
    dirs: BTreeSet<String>,
    cached: BTreeSet<String>,
    checks: BTreeSet<String>,
    cached_due: Option<Instant>,
    attempt: u8,
    not_before: Option<Instant>,
}

#[derive(Default)]
pub(in crate::fs) struct Queue {
    limit: AtomicU64,
    recent: crate::cache::RecentReads,
    pending: Mutex<(Option<Instant>, Work)>,
    changed: Condvar,
    stop: AtomicBool,
}

impl Queue {
    pub(in crate::fs) fn new(mib: u32, recent: crate::cache::RecentReads) -> Self {
        Self {
            recent,
            limit: AtomicU64::new(u64::from(mib) << 20),
            ..Self::default()
        }
    }

    pub(in crate::fs) fn enabled(&self) -> bool {
        self.limit.load(Ordering::Relaxed) != 0
    }

    pub(in crate::fs) fn set_limit(&self, mib: u32) {
        self.limit.store(u64::from(mib) << 20, Ordering::Relaxed);
    }

    pub(in crate::fs) fn remember(&self, path: &str, version: Version, when: Instant) {
        if when.elapsed() >= RECENT {
            return;
        }
        let mut recent = self.recent.lock();
        if recent.len() >= 4096 {
            recent.retain(|_, (when, _)| when.elapsed() < RECENT);
            if recent.len() >= 4096 && !recent.contains_key(path) {
                return;
            }
        }
        recent.insert(path.into(), (when, version));
    }

    pub(super) fn forget(&self, path: &str) {
        self.recent.lock().remove(path);
    }

    pub(in crate::fs) fn refreshed(&self, path: &str, item: &Item) {
        // Eviction must not make an unchanged revision look new again.
        if let Some(version) = &item.version
            && let Some((_, old)) = self.recent.lock().get_mut(path)
        {
            old.clone_from(version);
        }
    }

    pub(in crate::fs) fn changed_files(&self, dirty: &HashSet<String>) {
        if self.enabled() && !dirty.is_empty() {
            let mut pending = self.pending.lock();
            pending.1.cached.extend(dirty.iter().cloned());
            pending.1.cached_due = Some(Instant::now());
            pending.1.attempt = 0;
            self.changed.notify_one();
        }
    }

    // Browsing a directory after a restart can reveal an eTag change
    // missed by delta. Only schedule local checks, never new downloads.
    pub(in crate::fs) fn check_listing(&self, dir: &str, items: &Listing) {
        if self.enabled()
            && items
                .values()
                .any(|i| i.content.as_ref().is_some_and(|c| c.sha1.is_some()))
        {
            self.pending.lock().1.checks.insert(dir.to_owned());
            self.changed.notify_one();
        }
    }

    fn retry_cached(&self, dirs: BTreeSet<String>, deadline: Instant, throttled: bool) {
        let mut pending = self.pending.lock();
        pending.1.cached.extend(dirs);
        pending.1.cached_due = Some(deadline);
        // Only a server-requested backoff applies to scheduled pins too.
        if throttled {
            pending.1.not_before = pending.1.not_before.max(Some(deadline));
        }
    }

    fn retry_busy(&self, dirs: BTreeSet<String>, attempt: u8) {
        if dirs.is_empty() || attempt >= 5 {
            return;
        }
        let mut pending = self.pending.lock();
        pending.1.cached.extend(dirs);
        // A newer delta takes priority over a delayed retry.
        if pending.1.cached_due.is_none() {
            pending.1.cached_due =
                Some(Instant::now() + Duration::from_millis(100 << (2 * attempt)));
            pending.1.attempt = attempt + 1;
        }
        self.changed.notify_one();
    }

    pub(super) fn retry(&self, after: Option<&RetryAfter>) {
        let mut pending = self.pending.lock();
        let now = Instant::now();
        if let Some(after) = after {
            let limit = now.checked_add(after.0);
            pending.1.not_before = pending.1.not_before.max(limit);
        }
        pending.1.initial = true;
        pending.0 = Some(pending.0.unwrap_or(now + RETRY).min(now + RETRY));
        self.changed.notify_one();
    }

    fn add(&self, initial: bool, dirs: impl Iterator<Item = String>, due: Instant) {
        let mut pending = self.pending.lock();
        pending.1.initial |= initial;
        pending.1.dirs.extend(dirs);
        // A continuous stream of autosaves must not postpone the batch forever.
        if pending.0.is_none_or(|old| due < old) {
            pending.0 = Some(due);
            self.changed.notify_one();
        }
    }

    fn yield_to_pins(&self, dirs: &BTreeSet<String>, current: &str) -> bool {
        let mut pending = self.pending.lock();
        let now = Instant::now();
        if pending.0.is_none_or(|due| due > now) {
            return false;
        }
        // Rescan the current directory after pins. Already installed and
        // staged revisions are skipped by the normal version checks.
        pending
            .1
            .cached
            .extend(dirs.range(current.to_owned()..).cloned());
        pending.1.cached_due = Some(now);
        true
    }

    fn yield_checks_to_pins(&self, dir: &str) -> bool {
        let mut pending = self.pending.lock();
        if pending.0.is_none_or(|due| due > Instant::now()) {
            return false;
        }
        pending.1.checks.insert(dir.to_owned());
        true
    }

    fn next(&self, earliest: Instant) -> Option<Work> {
        let mut pending = self.pending.lock();
        while !self.stop.load(Ordering::Acquire) {
            if pending.1.disconnected {
                self.changed.wait(&mut pending);
                continue;
            }
            let limit = pending.1.not_before.unwrap_or(earliest).max(earliest);
            if let Some(due) = pending.1.cached_due
                && pending
                    .0
                    .is_none_or(|pins| pins.max(limit) > due.max(limit).max(Instant::now()))
            {
                if due.max(limit) > Instant::now() {
                    self.changed.wait_until(&mut pending, due.max(limit));
                    continue;
                }
                // Leave the regular one-minute pin deadline untouched.
                pending.1.cached_due = None;
                return Some(Work {
                    cached: std::mem::take(&mut pending.1.cached),
                    attempt: std::mem::take(&mut pending.1.attempt),
                    ..Work::default()
                });
            }
            if pending.0.is_none_or(|due| due > Instant::now())
                && let Some(dir) = pending.1.checks.pop_first()
            {
                return Some(Work {
                    checks: BTreeSet::from([dir]),
                    ..Work::default()
                });
            }
            match pending.0.map(|due| due.max(limit)) {
                None => self.changed.wait(&mut pending),
                Some(due) if due <= Instant::now() => {
                    let mut work = std::mem::take(&mut *pending).1;
                    pending.1.checks = std::mem::take(&mut work.checks);
                    pending.1.cached = std::mem::take(&mut work.cached);
                    pending.1.cached_due = work.cached_due.take();
                    pending.1.attempt = std::mem::take(&mut work.attempt);
                    return Some(work);
                }
                Some(due) => {
                    self.changed.wait_until(&mut pending, due);
                }
            }
        }
        None
    }
}

pub(in crate::fs) struct Refresh {
    queue: Arc<Queue>,
    worker: Option<JoinHandle<()>>,
    initial: bool,
}

impl Refresh {
    pub(in crate::fs) fn start(mount: &Mount) -> Result<Self> {
        let actions = Actions::new(mount);
        let queue = mount.pin_queue.clone();
        if let Some(link) = mount.drive.connectivity() {
            let target = Arc::downgrade(&queue);
            link.subscribe(move |down| {
                if let Some(queue) = target.upgrade() {
                    queue.pending.lock().1.disconnected = down;
                    queue.changed.notify_one();
                }
            });
        }
        let jobs = queue.clone();
        let worker = thread::Builder::new()
            .name("onedrive-pins".into())
            .spawn(move || {
                let mut earliest = Instant::now();
                while let Some(work) = jobs.next(earliest) {
                    let retry = match actions.refresh(&work, &jobs.stop) {
                        Ok(retry) => retry,
                        Err(_) if jobs.stop.load(Ordering::Acquire) => break,
                        Err(err) => {
                            // Don't let a new delta wake a throttled downloader early.
                            let delay = err
                                .downcast_ref::<RetryAfter>()
                                .map_or(RETRY, |r| RETRY.max(r.0));
                            let deadline = Instant::now()
                                .checked_add(delay)
                                .unwrap_or_else(|| Instant::now() + RETRY);
                            event!("refresh paused retry_s={}", delay.as_secs());
                            if !work.cached.is_empty() {
                                jobs.retry_cached(work.cached, deadline, err.is::<RetryAfter>());
                                continue;
                            }
                            earliest = deadline;
                            Work {
                                initial: true,
                                ..work
                            }
                        }
                    };
                    if retry.initial || !retry.dirs.is_empty() {
                        event!("pin refresh deferred directories={}", retry.dirs.len());
                        jobs.add(
                            retry.initial,
                            retry.dirs.into_iter(),
                            Instant::now() + RETRY,
                        );
                    }
                }
            })?;
        Ok(Self {
            queue,
            worker: Some(worker),
            initial: true,
        })
    }

    pub(in crate::fs) fn schedule(&mut self, dirty: &HashSet<String>) {
        self.queue.changed_files(dirty);
        if self.initial || !dirty.is_empty() {
            self.queue
                .add(self.initial, dirty.iter().cloned(), Instant::now() + BATCH);
            self.initial = false;
        }
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        {
            let _guard = self.queue.pending.lock();
            self.queue.stop.store(true, Ordering::Release);
            self.queue.changed.notify_one();
        }
        if self.worker.take().unwrap().join().is_err() {
            event!("pin refresh worker stopped unexpectedly");
        }
    }
}

impl Cache {
    // Range extents never overlap. Only count a complete set with a known
    // original size; a preview alone must not opt a file into refresh.
    fn complete_versions(&self, dir: &str) -> Result<BTreeMap<String, Version>> {
        let db = self.lookup.lock();
        let base = dir.trim_end_matches('/');
        let mut query = db.prepare_cached(
            "SELECT path,id,etag FROM files WHERE parent=?1 AND state='clean' AND id IS NOT NULL AND etag IS NOT NULL
             UNION ALL
             SELECT path,id,etag FROM ranges WHERE path>=?2 AND path<?3
               AND instr(substr(path,length(?2)+1),'/')=0
             GROUP BY path,id,etag HAVING count(total)=count(*) AND min(total)=max(total) AND sum(size)=max(total)"
        )?;
        Ok(query
            .query_map(
                params![dir, format!("{base}/"), format!("{base}0")],
                |row| {
                    Ok((
                        row.get(0)?,
                        Version {
                            id: row.get(1)?,
                            etag: row.get(2)?,
                        },
                    ))
                },
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(in crate::fs) fn publish_after_read(&self, next: &crate::fs::PinFetch) -> Result<bool> {
        let (dir, name) = split(&next.path);
        self.require_clean(&next.path)?;
        ensure!(
            !self.local_only(&next.path)?
                && self
                    .refresh_listing(dir)?
                    .and_then(|listing| listing.get(name).cloned())
                    .is_some_and(|item| !item.folder
                        && item.version == next.item.version
                        && item.size == next.item.size),
            "File changed while open"
        );
        let staged = next.staged.lock().take();
        if let Some(tmp) = staged {
            self.install(&next.path, Some(&next.item), false, tmp)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(in crate::fs) fn covered_by_pin(&self, path: &str) -> Result<bool> {
        Ok(self.lookup.lock().prepare_cached(
            "SELECT 1 FROM pins WHERE complete=1 AND (path='/' OR path=?1 OR instr(?1,path||'/')=1)"
        )?.exists([path])?)
    }

    pub(in crate::fs) fn refresh_listing(&self, dir: &str) -> Result<Option<Listing>> {
        // An intervening lookup may have already fetched the invalidated
        // listing. Never consult an expired offline snapshot here.
        let Some((checked, bytes)) = self.snapshot(dir)? else {
            return Ok(None);
        };
        if checked < 0 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    // Avoid opening, touching the LRU, or taking a live handle on unchanged files.
    fn current_copy(&self, path: &str, item: &Item) -> Result<bool> {
        let Some(version) = item.version.as_ref() else {
            return Ok(false);
        };
        let size = i64::try_from(item.size)?;
        let blob: Option<String> = self.lookup.lock().prepare_cached(
            "SELECT blob FROM files WHERE path=? AND id=? AND etag=? AND size=? AND state='clean'",
        )?.query_row(params![path, version.id, version.etag, size], |r| r.get(0)).optional()?;
        Ok(blob.is_some_and(|blob| {
            self.blobs
                .join(blob)
                .metadata()
                .is_ok_and(|m| m.len() == item.size)
        }))
    }

    fn listed(&self, path: &str) -> Result<bool> {
        Ok(self
            .lookup
            .lock()
            .prepare_cached("SELECT 1 FROM directories WHERE path=? AND checked>=0")?
            .exists([path])?)
    }
}

impl Actions {
    pub(super) fn reuse_verified_copy(&self, path: &str, item: &Item, stop: &AtomicBool) -> bool {
        self.cache
            .verify_copy(path, item, || {
                ensure!(!stop.load(Ordering::Acquire), "Stopping");
                Ok(())
            })
            .unwrap_or(false)
    }

    fn refresh_cached(
        &self,
        dirs: &BTreeSet<String>,
        stop: &AtomicBool,
    ) -> Result<BTreeSet<String>> {
        let mut busy = BTreeSet::new();
        let limit = self
            .pin_queue
            .limit
            .load(Ordering::Relaxed)
            .min(self.cache.limit);
        if limit == 0 {
            return Ok(busy);
        }
        let mut watched = BTreeMap::<String, BTreeMap<String, Version>>::new();
        {
            let mut recent = self.pin_queue.recent.lock();
            recent.retain(|_, (when, _)| when.elapsed() < RECENT);
            for (path, (_, version)) in recent.iter() {
                let dir = split(path).0;
                if dirs.contains(dir) {
                    watched
                        .entry(dir.into())
                        .or_default()
                        .insert(path.clone(), version.clone());
                }
            }
        }
        let nodes: Vec<_> = self
            .index
            .lock()
            .paths
            .values()
            .filter(|node| dirs.contains(split(&node.path).0))
            .cloned()
            .collect();
        for node in nodes {
            let Some(live) = node.live.try_lock() else {
                busy.insert(split(&node.path).0.to_owned());
                continue;
            };
            if let Some(watch) = live.as_ref().and_then(|l| l.watch.as_ref()) {
                watched
                    .entry(split(&node.path).0.into())
                    .or_default()
                    .insert(node.path.clone(), watch.version.clone());
            }
        }
        let start = Instant::now();
        for dir in dirs {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            if self.pin_queue.yield_to_pins(dirs, dir) {
                break;
            }
            if self.cache.relative(dir).is_err()
                || self.cache.local_only(dir)?
                || self.cache.covered_by_pin(dir)?
            {
                continue;
            }
            let mut candidates = watched.remove(dir).unwrap_or_default();
            candidates.extend(self.cache.complete_versions(dir)?);
            if candidates.is_empty() {
                continue;
            }
            let listing = match self.cache.refresh_listing(dir)? {
                Some(listing) => listing,
                None => match self.list(dir, start, stop) {
                    Ok(listing) => listing,
                    Err(e) if e.is::<RetryAfter>() || e.is::<reqwest::Error>() => return Err(e),
                    // A concurrent directory refresh can win publication.
                    // Only use its listing if it is still current.
                    Err(e) => match self.cache.refresh_listing(dir)? {
                        Some(listing) => listing,
                        None => {
                            if e.is::<super::ListingBusy>() {
                                busy.insert(dir.clone());
                            }
                            continue;
                        }
                    },
                },
            };
            for (path, old) in candidates {
                let Some(item) = listing.get(split(&path).1) else {
                    continue;
                };
                if item.folder || item.version.as_ref().is_none_or(|v| *v == old) {
                    continue;
                }
                if self.pin_queue.yield_to_pins(dirs, dir) {
                    return Ok(busy);
                }
                if self.reuse_verified_copy(&path, item, stop)
                    || item.size > limit
                    || self.cache.current_copy(&path, item)?
                    || self.cache.covered_by_pin(&path)?
                {
                    continue;
                }
                if self.pin_queue.yield_to_pins(dirs, dir) {
                    return Ok(busy);
                }
                match self.pin_file(&path, item, stop, Download::Cached) {
                    Ok(()) => {}
                    Err(e) if e.is::<RetryAfter>() || e.is::<reqwest::Error>() => return Err(e),
                    Err(e) if e.is::<super::ListingBusy>() => {
                        busy.insert(dir.clone());
                    }
                    Err(e) if Cache::allocation_failed(&e) => return Ok(busy),
                    Err(_) => continue,
                }
            }
        }
        Ok(busy)
    }

    fn refresh(&self, work: &Work, stop: &AtomicBool) -> Result<Work> {
        let mut retry = Work::default();
        for dir in &work.checks {
            if let Some(listing) = self.cache.refresh_listing(dir)? {
                for (path, old) in self.cache.complete_versions(dir)? {
                    ensure!(!stop.load(Ordering::Acquire), "Stopping");
                    if let Some(item) = listing.get(split(&path).1)
                        && item.version.as_ref().is_some_and(|v| *v != old)
                        && !self.cache.local_only(&path)?
                    {
                        if self.pin_queue.yield_checks_to_pins(dir) {
                            return Ok(retry);
                        }
                        self.reuse_verified_copy(&path, item, stop);
                    }
                }
            }
        }
        if !work.checks.is_empty() {
            return Ok(retry);
        }
        if !work.cached.is_empty() {
            let busy = self.refresh_cached(&work.cached, stop)?;
            self.pin_queue.retry_busy(busy, work.attempt);
            return Ok(retry);
        }
        if work.initial {
            retry.initial = self.resume_pins(stop)?;
        }
        let pins = self
            .cache
            .lookup
            .lock()
            .prepare("SELECT path FROM pins WHERE complete=1")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        if pins.is_empty() {
            self.cache.deferred_space.lock().clear();
            return Ok(retry);
        }
        let covers = |path: &str| {
            Path::new(path)
                .ancestors()
                .any(|p| p.to_str().is_some_and(|s| pins.contains(s)))
        };
        let parents: HashSet<_> = pins
            .iter()
            .flat_map(|p| Path::new(p).ancestors().skip(1))
            .collect();
        let mut dirs = work.dirs.clone();
        // Recover missed downloads across restarts even if the delta cursor
        // advanced before shutdown. A valid local listing costs no Graph call.
        if work.initial {
            dirs.insert(self.cache.root().to_owned());
        }
        let start = Instant::now();
        let mut updated = 0;
        while let Some(dir) = dirs.pop_first() {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            ensure!(
                !self.drive.disconnected(),
                crate::drive::error(libc::ENETDOWN)
            );
            let inherited = covers(&dir);
            if (!inherited && !parents.contains(Path::new(&dir)))
                || self.cache.relative(&dir).is_err()
                || self.cache.local_only(&dir)?
            {
                self.cache.deferred_space.lock().remove(&dir);
                continue;
            }
            let listing = match self.cache.refresh_listing(&dir)? {
                Some(listing) => listing,
                None => match self.list(&dir, start, stop) {
                    Ok(listing) => listing,
                    Err(e) if super::pin::allocation_failed(&e) => {
                        self.cache.deferred_space.lock().insert(dir);
                        return Err(e);
                    }
                    Err(e) => {
                        if e.is::<RetryAfter>() || e.is::<reqwest::Error>() {
                            return Err(e);
                        }
                        if e.downcast_ref::<std::io::Error>()
                            .and_then(|e| e.raw_os_error())
                            != Some(libc::ENOENT)
                        {
                            retry.dirs.insert(dir);
                        } else {
                            self.cache.deferred_space.lock().remove(&dir);
                        }
                        continue;
                    }
                },
            };
            let mut blocked = false;
            for (name, item) in listing {
                ensure!(!stop.load(Ordering::Acquire), "Stopping");
                ensure!(
                    !self.drive.disconnected(),
                    crate::drive::error(libc::ENETDOWN)
                );
                let path = format!("{}/{name}", dir.trim_end_matches('/'));
                let pinned = inherited || pins.contains(&path);
                if item.folder {
                    // New subtrees have no listing yet. Other existing children
                    // get their own invalidations, so skip an unrelated walk.
                    if (pinned || parents.contains(Path::new(&path)))
                        && (work.initial || !self.cache.listed(&path)?)
                    {
                        dirs.insert(path);
                    }
                } else if pinned
                    && !self.cache.current_copy(&path, &item)?
                    && !self.cache.local_only(&path)?
                {
                    match self.pin_file(&path, &item, stop, Download::Refresh) {
                        Ok(()) => updated += 1,
                        Err(e) if e.is::<RetryAfter>() || e.is::<reqwest::Error>() => {
                            return Err(e);
                        }
                        Err(e)
                            if super::pin::allocation_failed(&e)
                                || e.is::<crate::cache::DownloadLimit>() =>
                        {
                            self.cache.deferred_space.lock().insert(dir.clone());
                            blocked = true;
                            if super::pin::allocation_failed(&e) {
                                return Err(e);
                            }
                            retry.dirs.insert(dir.clone());
                        }
                        Err(_) => {
                            retry.dirs.insert(dir.clone());
                        }
                    }
                }
            }
            if !blocked && !retry.dirs.contains(&dir) {
                self.cache.deferred_space.lock().remove(&dir);
            }
        }
        event!(
            "pin refresh complete updated={updated} deferred={}",
            retry.dirs.len()
        );
        Ok(retry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{Drive, Local};
    use std::fs;

    fn changed(dir: &str) -> Work {
        Work {
            initial: false,
            dirs: BTreeSet::from([dir.to_owned()]),
            ..Default::default()
        }
    }

    #[test]
    fn rechecks_large_clean_files_without_downloading_on_delta_or_browse() -> Result<()> {
        use sha1::{Digest, Sha1};
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let bytes = vec![42u8; (5 << 20) + 1];
        let remote = drive.0.join("clip");
        fs::write(&remote, &bytes)?;
        let mut listing = drive.list("/")?;
        let cache = Cache::open(&tmp.path().join("state"), 10 << 20)?;
        cache.bind(&drive)?;
        cache.store_directory("/", &listing)?;
        cache.acquire(&drive, "/clip", Some(&listing["clip"]), false, false)?;
        cache.release("/clip")?;
        fs::remove_file(remote)?;
        use crate::drive::Replacement;
        use std::fs::File;
        struct Remote(String, Listing);
        impl Drive for Remote {
            fn identity(&self) -> String {
                self.0.clone()
            }
            fn list(&self, _: &str) -> Result<Listing> {
                Ok(self.1.clone())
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
        let item = listing.get_mut("clip").unwrap();
        item.version.as_mut().unwrap().etag = "browse".into();
        item.content = Some(Box::new(crate::drive::FileContent {
            tag: None,
            sha1: Some(format!("{:x}", Sha1::digest(&bytes))),
            quick_xor: None,
        }));
        let remote = Remote(drive.identity(), listing.clone());
        let mount = Mount::new(Box::new(remote), cache, false, BATCH)?;
        let actions = Actions::new(&mount);
        for revision in ["browse", "delta"] {
            if revision == "browse" {
                let root = mount.index.lock().nodes[0].clone();
                actions.fetch(
                    "/",
                    Instant::now(),
                    &false.into(),
                    super::super::Fetch::Background(&root, 0),
                )?;
                assert!(mount.pin_queue.pending.lock().1.checks.contains("/"));
            } else {
                listing
                    .get_mut("clip")
                    .unwrap()
                    .version
                    .as_mut()
                    .unwrap()
                    .etag = revision.into();
                mount.cache.store_directory("/", &listing)?;
                mount.pin_queue.changed_files(&HashSet::from(["/".into()]));
            }
            assert!(!mount.cache.current_copy("/clip", &listing["clip"])?);
            let work = mount.pin_queue.next(Instant::now()).unwrap();
            actions.refresh(&work, &AtomicBool::new(false))?;
            assert!(mount.cache.current_copy("/clip", &listing["clip"])?);
        }
        // Simulate a restart after a new listing was saved but before
        // background verification ran. Neither disk hit needs the network.
        drop(actions);
        drop(mount);
        for browse in [true, false] {
            let cache = Cache::open(&tmp.path().join("state"), 10 << 20)?;
            let drive = Local(tmp.path().join("remote"));
            cache.bind(&drive)?;
            listing
                .get_mut("clip")
                .unwrap()
                .version
                .as_mut()
                .unwrap()
                .etag = format!("disk-{browse}");
            cache.store_directory("/", &listing)?;
            drop(cache);
            let cache = Cache::open(&tmp.path().join("state"), 10 << 20)?;
            cache.bind(&drive)?;
            let mut mount = Mount::new(Box::new(drive), cache, false, BATCH)?;
            mount.refresh = Some(crate::fs::browse::Refresh::start(&mount)?);
            let root = mount.index.lock().nodes[0].clone();
            mount.with_listing(&root, browse, |items| assert_eq!(items, &listing))?;
            assert!(mount.pin_queue.pending.lock().1.checks.contains("/"));
            let work = mount.pin_queue.next(Instant::now()).unwrap();
            Actions::new(&mount).refresh(&work, &AtomicBool::new(false))?;
            assert!(mount.cache.current_copy("/clip", &listing["clip"])?);
        }
        Ok(())
    }

    #[test]
    fn disabling_refresh_keeps_the_worker_queue() -> Result<()> {
        for delta_first in [true, false] {
            let tmp = tempfile::tempdir()?;
            let drive = Local(tmp.path().join("remote"));
            fs::create_dir(&drive.0)?;
            let cache = Cache::open(&tmp.path().join("state"), 1 << 20)?;
            let mount = Mount::new(Box::new(drive), cache, false, BATCH)?;
            let queue = mount.pin_queue.clone();
            let mount = if delta_first {
                mount.with_delta(BATCH)?.with_cache_refresh_mib(0)
            } else {
                mount.with_cache_refresh_mib(0).with_delta(BATCH)?
            };
            assert!(Arc::ptr_eq(&queue, &mount.pin_queue));
            assert!(!queue.enabled());
        }
        Ok(())
    }

    #[test]
    fn only_throttled_cached_retries_delay_pins() {
        let queue = Queue::new(5, Default::default());
        let now = Instant::now();
        let deadline = now + RETRY;
        let dirs = BTreeSet::from(["/cached".into()]);
        queue.add(false, ["/pin".into()].into_iter(), now);
        queue.retry_cached(dirs.clone(), deadline, false);
        assert_eq!(queue.pending.lock().1.not_before, None);
        assert_eq!(
            queue.next(now).unwrap().dirs,
            BTreeSet::from(["/pin".into()])
        );
        assert_eq!(queue.pending.lock().1.cached_due, Some(deadline));
        queue.retry_cached(dirs, deadline, true);
        assert_eq!(queue.pending.lock().1.not_before, Some(deadline));
    }

    #[test]
    fn due_pins_preempt_and_requeue_a_directory_checksum_scan() {
        let queue = Queue::new(5, Default::default());
        let now = Instant::now();
        assert!(!queue.yield_checks_to_pins("/photos"));
        queue.add(false, ["/pin".into()].into_iter(), now);
        assert!(queue.yield_checks_to_pins("/photos"));
        assert_eq!(
            queue.next(now).unwrap().dirs,
            BTreeSet::from(["/pin".into()])
        );
        assert_eq!(
            queue.next(now).unwrap().checks,
            BTreeSet::from(["/photos".into()])
        );
    }

    #[test]
    fn due_pins_preempt_the_rest_of_a_cached_batch() {
        let queue = Queue::new(5, Default::default());
        let dirs = BTreeSet::from(["/a".into(), "/b".into(), "/c".into()]);
        let now = Instant::now();
        queue.add(false, ["/pin".into()].into_iter(), now);
        assert!(queue.yield_to_pins(&dirs, "/b"));
        assert_eq!(
            queue.next(now).unwrap().dirs,
            BTreeSet::from(["/pin".into()])
        );
        assert_eq!(
            queue.next(now).unwrap().cached,
            BTreeSet::from(["/b".into(), "/c".into()])
        );
    }

    #[test]
    fn cached_changes_run_immediately_without_advancing_pins() {
        let queue = Queue::new(5, Default::default());
        let future = Instant::now() + BATCH;
        queue.add(true, ["/".into()].into_iter(), future);
        queue.changed_files(&HashSet::from(["/".into()]));
        let work = queue.next(Instant::now()).unwrap();
        assert_eq!(work.cached, BTreeSet::from(["/".into()]));
        assert!(!work.initial && work.dirs.is_empty());
        assert_eq!(queue.pending.lock().0, Some(future));
        let disabled = Queue::new(0, Default::default());
        disabled.changed_files(&HashSet::from(["/".into()]));
        assert!(disabled.pending.lock().1.cached.is_empty());
    }

    #[test]
    fn busy_reader_does_not_block_siblings_and_retries_without_new_delta() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&tmp.path().join("state"), 1 << 20)?;
        cache.bind(&drive)?;
        for name in ["a", "b"] {
            fs::write(drive.0.join(name), "old")?;
            let path = format!("/{name}");
            cache.acquire(&drive, &path, Some(&drive.list("/")?[name]), false, false)?;
            cache.release(&path)?;
            fs::write(drive.0.join(name), "updated")?;
        }
        let listing = drive.list("/")?;
        cache.store_directory("/", &listing)?;
        let mount = Mount::new(Box::new(drive), cache, false, BATCH)?;
        let actions = Actions::new(&mount);
        let node = mount.index.lock().register("/a".into());
        let guard = node.live.lock();
        let stop = AtomicBool::new(false);
        let queue = &mount.pin_queue;
        queue.changed_files(&HashSet::from(["/".into()]));
        actions.refresh(&queue.next(Instant::now()).unwrap(), &stop)?;
        assert!(!mount.cache.current_copy("/a", &listing["a"])?);
        assert!(mount.cache.current_copy("/b", &listing["b"])?);
        drop(guard);
        let parent = mount.index.lock().register("/".into());
        let listing_guard = parent.listing.lock();
        for attempt in 1..=2 {
            {
                let mut pending = queue.pending.lock();
                assert_eq!(pending.1.attempt, attempt);
                pending.1.cached_due = Some(Instant::now());
            }
            let work = queue.next(Instant::now()).unwrap();
            if attempt == 2 {
                drop(listing_guard);
                actions.refresh(&work, &stop)?;
                break;
            }
            actions.refresh(&work, &stop)?;
        }
        assert!(mount.cache.current_copy("/a", &listing["a"])?);
        assert!(queue.pending.lock().1.cached.is_empty());
        Ok(())
    }

    #[test]
    fn cached_refresh_checks_coverage_size_recency_and_local_edits() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&tmp.path().join("state"), 32 << 20)?;
        cache.bind(&drive)?;
        for name in [
            "full",
            "chunks",
            "partial",
            "large",
            "unchanged",
            "edited",
            "recent",
            "expired",
            "cold",
        ] {
            fs::write(drive.0.join(name), b"old")?;
        }
        let old = drive.list("/")?;
        for name in ["full", "large", "edited"] {
            let path = format!("/{name}");
            cache.acquire(&drive, &path, Some(&old[name]), false, false)?;
            if name == "edited" {
                cache.start_edit(&path)?;
            }
            cache.release(&path)?;
        }
        for name in ["chunks", "partial", "unchanged"] {
            cache.read_range(
                &drive,
                &format!("/{name}"),
                &old[name],
                &mut Default::default(),
                0,
                &mut [0; 3],
            )?;
        }
        cache
            .db
            .lock()
            .execute("UPDATE ranges SET total=50 WHERE path='/partial'", [])?;
        for name in old.keys().filter(|n| *n != "unchanged") {
            fs::write(drive.0.join(name), b"new contents")?;
        }
        fs::write(drive.0.join("large"), vec![0; (1 << 20) + 1])?;
        fs::write(drive.0.join("full"), vec![0; 1 << 20])?;
        let listing = drive.list("/")?;
        cache.store_directory("/", &listing)?;
        let mount = Mount::new(Box::new(drive), cache, false, BATCH)?.with_cache_refresh_mib(1);
        for name in ["recent", "expired"] {
            let when = if name == "expired" {
                Instant::now() - RECENT
            } else {
                Instant::now()
            };
            mount.pin_queue.remember(
                &format!("/{name}"),
                old[name].version.clone().unwrap(),
                when,
            );
        }
        assert!(!mount.pin_queue.recent.lock().contains_key("/expired"));
        let read_at = mount.pin_queue.recent.lock()["/recent"].0;
        let actions = Actions::new(&mount);
        mount.cache.simulate_space(2000 << 20, 1 << 20);
        actions.refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
        assert!(mount.cache.current_copy("/full", &old["full"])?);
        mount.cache.simulate_space(2000 << 20, 500 << 20);
        for _ in 0..2 {
            actions.refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
        }
        for (name, item) in listing {
            let path = format!("/{name}");
            assert_eq!(
                mount.cache.current_copy(&path, &item)?,
                matches!(name.as_str(), "full" | "chunks" | "recent"),
                "{name}"
            );
            assert!(!mount.cache.covered_by_pin(&path)?);
        }
        assert!(mount.cache.unsynced("/edited")?.is_some());
        assert_eq!(mount.pin_queue.recent.lock()["/recent"].0, read_at);
        mount.cache.discard("/recent")?;
        actions.refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
        assert!(
            !mount
                .cache
                .current_copy("/recent", &mount.drive.list("/")?["recent"])?
        );
        Ok(())
    }

    #[test]
    fn reused_copies_keep_remote_time_and_do_not_download_again_after_eviction() -> Result<()> {
        for tagged in [true, false] {
            let tmp = tempfile::tempdir()?;
            let drive = Local(tmp.path().join("remote"));
            fs::create_dir(&drive.0)?;
            fs::write(drive.0.join("notes"), b"abc")?;
            let mut listing = drive.list("/")?;
            listing.get_mut("notes").unwrap().content = Some(Box::new(crate::drive::FileContent {
                tag: tagged.then(|| "content".into()),
                sha1: Some("a9993e364706816aba3e25717850c26c9cd0d89d".into()),
                quick_xor: None,
            }));
            let cache = Cache::open(&tmp.path().join("state"), 1 << 20)?;
            cache.bind(&drive)?;
            cache.store_directory("/", &listing)?;
            let old = &listing["notes"];
            cache.acquire(&drive, "/notes", Some(old), false, false)?;
            cache.release("/notes")?;
            let mount = Mount::new(Box::new(drive), cache, false, BATCH)?;
            let actions = Actions::new(&mount);
            let when = Instant::now() - Duration::from_secs(120);
            let version = old.version.clone().unwrap();
            mount.pin_queue.remember("/notes", version.clone(), when);
            let old_time = old.modified;
            let updated = listing.get_mut("notes").unwrap();
            updated.version.as_mut().unwrap().etag = "metadata".into();
            updated.modified = std::time::UNIX_EPOCH + Duration::from_secs(1234567890);
            let cache = &mount.cache;
            if tagged {
                cache.db.lock().execute_batch(
                    "CREATE TEMP TRIGGER reject_listing BEFORE INSERT ON directories
                     BEGIN SELECT RAISE(ABORT,'failed listing'); END;",
                )?;
                assert!(cache.store_directory("/", &listing).is_err());
                cache
                    .db
                    .lock()
                    .execute_batch("DROP TRIGGER reject_listing")?;
                assert_eq!(
                    mount.pin_queue.recent.lock()["/notes"],
                    (when, version.clone())
                );
                let mut prior = listing["notes"].clone();
                prior.version = Some(version);
                prior.modified = old_time;
                let file = cache.cached("/notes", Some(&prior), false)?.unwrap();
                assert_eq!(file.metadata()?.modified()?, old_time);
                drop(file);
                cache.release("/notes")?;
            }
            cache.store_directory("/", &listing)?;
            let item = &listing["notes"];
            if !tagged {
                assert!(actions.reuse_verified_copy("/notes", item, &AtomicBool::new(false)));
            }
            assert_eq!(
                mount.pin_queue.recent.lock()["/notes"],
                (when, item.version.clone().unwrap())
            );
            let file = cache.cached("/notes", Some(item), false)?.unwrap();
            assert_eq!(file.metadata()?.modified()?, item.modified);
            drop(file);
            cache.release("/notes")?;
            cache.discard("/notes")?;
            actions.refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
            assert!(!cache.current_copy("/notes", item)?);
        }
        Ok(())
    }

    #[test]
    fn reader_publication_advances_version_without_renewing_recent_read() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("notes"), b"old")?;
        let old = drive.list("/")?["notes"].version.clone().unwrap();
        fs::write(drive.0.join("notes"), b"new contents")?;
        let listing = drive.list("/")?;
        let item = &listing["notes"];
        let cache = Cache::open(&tmp.path().join("state"), 1 << 20)?;
        let mount =
            Mount::new(Box::new(Local(drive.0.clone())), cache, false, BATCH)?.with_delta(BATCH)?;
        let when = Instant::now() - Duration::from_secs(120);
        mount.pin_queue.remember("/notes", old, when);
        mount.cache.store_directory("/", &listing)?;
        let node = mount.index.lock().register("/notes".into());
        let staged = mount.cache.stage(&drive, "/notes", Some(item), false)?;
        let fetch = Arc::new(crate::fs::PinFetch {
            path: "/notes".into(),
            item: item.clone(),
            staged: Mutex::new(Some(staged)),
            optional_refresh: Some(mount.pin_queue.clone()),
            budget: Mutex::default(),
            failure: Mutex::default(),
        });
        *node.refresh.lock() = Arc::downgrade(&fetch);
        let handle = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
        let mut prefix = [0; 3];
        assert_eq!(
            crate::fs::reads::read_prefix(&mount, node.ino, &mut prefix)?,
            3
        );
        assert_eq!(&prefix, b"new");
        assert!(fetch.staged.lock().is_none());
        mount.finish(&node, handle, true)?;
        assert_eq!(
            mount.pin_queue.recent.lock()["/notes"],
            (when, item.version.clone().unwrap())
        );
        mount.cache.discard("/notes")?;
        Actions::new(&mount).refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
        assert!(!mount.cache.current_copy("/notes", item)?);
        Ok(())
    }

    #[test]
    fn later_preview_does_not_displace_staged_readers_ranges() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("open"), vec![1; 1 << 20])?;
        fs::write(drive.0.join("preview"), vec![3; 1 << 20])?;
        let cache = Cache::open(&tmp.path().join("state"), 2 << 20)?;
        cache.bind(&drive)?;
        let old = &drive.list("/")?["open"];
        for offset in [0, 1 << 19] {
            cache.read_range(
                &drive,
                "/open",
                old,
                &mut Default::default(),
                offset,
                &mut vec![0; 1 << 19],
            )?;
        }
        let mount =
            Mount::new(Box::new(Local(drive.0.clone())), cache, false, BATCH)?.with_delta(BATCH)?;
        let node = mount.index.lock().register("/open".into());
        let handle = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
        fs::write(drive.0.join("open"), vec![2; (1 << 20) - 1])?;
        let latest = drive.list("/")?;
        mount.cache.store_directory("/", &latest)?;
        *mount.index.lock().paths["/"].listing.lock() = None;
        Actions::new(&mount).refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
        assert!(node.live.lock().as_ref().unwrap().next_copy.is_some());
        mount.cache.read_range(
            &drive,
            "/preview",
            &latest["preview"],
            &mut Default::default(),
            0,
            &mut vec![0; 1 << 19],
        )?;
        mount.cache.simulate_space(2000 << 20, 1 << 20);
        mount.cache.evict()?;
        mount.cache.simulate_space(2000 << 20, 500 << 20);
        for offset in [1 << 19, 0] {
            let mut bytes = [0; 8];
            mount.cache.read_range(
                &drive,
                "/open",
                old,
                &mut Default::default(),
                offset,
                &mut bytes,
            )?;
            assert_eq!(bytes, [1; 8]);
        }
        mount.finish(&node, handle, true)?;
        assert!(!mount.cache.range_readers.active());
        Ok(())
    }

    #[test]
    fn tight_cache_defers_replacement_until_old_ranges_are_released() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("open"), vec![1; 1 << 20])?;
        let cache = Cache::open(&tmp.path().join("state"), 1 << 20)?;
        cache.bind(&drive)?;
        let old = &drive.list("/")?["open"];
        for offset in [0, 1 << 19] {
            cache.read_range(
                &drive,
                "/open",
                old,
                &mut Default::default(),
                offset,
                &mut vec![0; 1 << 19],
            )?;
        }
        let mount =
            Mount::new(Box::new(Local(drive.0.clone())), cache, false, BATCH)?.with_delta(BATCH)?;
        let node = mount.index.lock().register("/open".into());
        let handle = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
        mount
            .pin_queue
            .remember("/other", old.version.clone().unwrap(), Instant::now());
        fs::write(drive.0.join("other"), vec![3; 1 << 18])?;
        fs::write(drive.0.join("open"), vec![2; 1 << 19])?;
        let latest = drive.list("/")?;
        mount.cache.store_directory("/", &latest)?;
        *mount.index.lock().paths["/"].listing.lock() = None;
        let actions = Actions::new(&mount);
        let stop = AtomicBool::new(false);
        actions.refresh_cached(&changed("/").dirs, &stop)?;
        assert!(node.live.lock().as_ref().unwrap().refresh_on_close);
        assert!(!mount.cache.current_copy("/other", &latest["other"])?);
        mount.cache.simulate_space(2000 << 20, 1 << 20);
        actions.refresh_cached(&changed("/").dirs, &stop)?;
        mount.cache.simulate_space(2000 << 20, 500 << 20);
        for offset in [1 << 19, 0] {
            let mut bytes = [0; 8];
            mount.cache.read_range(
                &drive,
                "/open",
                old,
                &mut Default::default(),
                offset,
                &mut bytes,
            )?;
            assert_eq!(bytes, [1; 8]);
        }
        mount.finish(&node, handle, true)?;
        actions.refresh_cached(&changed("/").dirs, &stop)?;
        assert!(mount.cache.current_copy("/open", &latest["open"])?);
        assert!(mount.cache.current_copy("/other", &latest["other"])?);
        Ok(())
    }

    #[test]
    fn a_save_reclaims_a_staged_update_before_cached_ranges() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("open"), b"old")?;
        let cache = Cache::open(&tmp.path().join("state"), 8 << 20)?;
        cache.bind(&drive)?;
        let old = &drive.list("/")?["open"];
        cache.read_range(
            &drive,
            "/open",
            old,
            &mut Default::default(),
            0,
            &mut [0; 3],
        )?;
        let mount =
            Mount::new(Box::new(Local(drive.0.clone())), cache, false, BATCH)?.with_delta(BATCH)?;
        let node = mount.index.lock().register("/open".into());
        let reader = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
        fs::write(drive.0.join("open"), vec![2; 1 << 20])?;
        let latest = drive.list("/")?;
        mount.cache.store_directory("/", &latest)?;
        *mount.index.lock().paths["/"].listing.lock() = None;
        Actions::new(&mount).refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
        assert_eq!(mount.cache.staged_updates.load(Ordering::Relaxed), 1 << 20);
        mount.cache.simulate_space(2000 << 20, 64 << 20);
        let save = mount.cache.reserve_save(1 << 19)?;
        assert_eq!(mount.cache.staged_updates.load(Ordering::Relaxed), 0);
        let mut bytes = [0; 3];
        mount
            .cache
            .read_range(&drive, "/open", old, &mut Default::default(), 0, &mut bytes)?;
        assert_eq!(&bytes, b"old");
        drop(save);
        mount.cache.simulate_space(2000 << 20, 500 << 20);
        mount.finish(&node, reader, true)?;
        assert!(!mount.cache.current_copy("/open", &latest["open"])?);
        assert_eq!(mount.cache.staged_updates.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn publishing_protects_a_reader_opened_after_staging() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("a"), b"old")?;
        fs::write(drive.0.join("b"), vec![1; 1 << 20])?;
        let cache = Cache::open(&tmp.path().join("state"), 8 << 20)?;
        cache.bind(&drive)?;
        let old = &drive.list("/")?["b"];
        for offset in [0, 1 << 19] {
            cache.read_range(
                &drive,
                "/b",
                old,
                &mut Default::default(),
                offset,
                &mut vec![0; 1 << 19],
            )?;
        }
        let mount =
            Mount::new(Box::new(Local(drive.0.clone())), cache, false, BATCH)?.with_delta(BATCH)?;
        let a = mount.index.lock().register("/a".into());
        let first = mount.begin(&a, fuser::OpenFlags(libc::O_RDONLY), false)?;
        fs::write(drive.0.join("a"), b"updated")?;
        mount.cache.store_directory("/", &drive.list("/")?)?;
        *mount.index.lock().paths["/"].listing.lock() = None;
        Actions::new(&mount).refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
        assert_eq!(mount.cache.staged_updates.load(Ordering::Relaxed), 7);
        let b = mount.index.lock().register("/b".into());
        let second = mount.begin(&b, fuser::OpenFlags(libc::O_RDONLY), false)?;
        fs::write(drive.0.join("b"), b"changed")?;
        mount.cache.simulate_space(2000 << 20, 1 << 20);
        mount.finish(&a, first, true)?;
        assert_eq!(mount.cache.staged_updates.load(Ordering::Relaxed), 0);
        mount.cache.simulate_space(2000 << 20, 500 << 20);
        for offset in [1 << 19, 0] {
            let mut bytes = [0; 8];
            mount.cache.read_range(
                &drive,
                "/b",
                old,
                &mut Default::default(),
                offset,
                &mut bytes,
            )?;
            assert_eq!(bytes, [1; 8]);
        }
        mount.finish(&b, second, true)
    }

    #[test]
    fn staged_reader_updates_share_the_cache_budget() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        for name in ["a", "b"] {
            fs::write(drive.0.join(name), "old")?;
        }
        let mount = Mount::new(
            Box::new(Local(drive.0.clone())),
            Cache::open(&tmp.path().join("state"), 8)?,
            false,
            BATCH,
        )?
        .with_delta(BATCH)?;
        let mut handles = Vec::new();
        for name in ["a", "b"] {
            let node = mount.index.lock().register(format!("/{name}"));
            let handle = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
            handles.push((node, handle));
            fs::write(drive.0.join(name), "updated")?;
        }
        mount.cache.store_directory("/", &drive.list("/")?)?;
        *mount.index.lock().paths["/"].listing.lock() = None;
        Actions::new(&mount).refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
        assert_eq!(mount.cache.staged_updates.load(Ordering::Relaxed), 7);
        assert!(
            handles[0]
                .0
                .live
                .lock()
                .as_ref()
                .unwrap()
                .next_copy
                .is_some()
        );
        assert!(
            handles[1]
                .0
                .live
                .lock()
                .as_ref()
                .unwrap()
                .next_copy
                .is_none()
        );
        for (node, handle) in handles {
            mount.finish(&node, handle, true)?;
        }
        assert_eq!(mount.cache.staged_updates.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn cached_refresh_stages_for_open_reader_and_revalidates_at_close() -> Result<()> {
        for superseded in [false, true] {
            let tmp = tempfile::tempdir()?;
            let drive = Local(tmp.path().join("remote"));
            fs::create_dir(&drive.0)?;
            fs::write(drive.0.join("open"), b"old")?;
            let cache = Cache::open(&tmp.path().join("state"), 8 << 20)?;
            let mount = Mount::new(Box::new(Local(drive.0.clone())), cache, false, BATCH)?
                .with_delta(BATCH)?;
            let node = mount.index.lock().register("/open".into());
            let reader = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
            fs::write(drive.0.join("open"), b"updated")?;
            let listing = drive.list("/")?;
            mount.cache.store_directory("/", &listing)?;
            *mount.index.lock().paths["/"].listing.lock() = None;
            Actions::new(&mount).refresh_cached(&changed("/").dirs, &AtomicBool::new(false))?;
            assert!(node.live.lock().as_ref().unwrap().next_copy.is_some());
            assert!(!mount.cache.current_copy("/open", &listing["open"])?);
            if superseded {
                fs::write(drive.0.join("open"), b"changed again")?;
                mount.cache.store_directory("/", &drive.list("/")?)?;
            }
            mount.finish(&node, reader, true)?;
            assert_eq!(
                mount.cache.current_copy("/open", &listing["open"])?,
                !superseded
            );
        }
        Ok(())
    }

    #[test]
    fn manual_pin_throttle_survives_coalescing() {
        let queue = Queue::default();
        let now = Instant::now();
        queue.add(false, ["/a".into()].into_iter(), now + BATCH);
        queue.retry(Some(&RetryAfter(Duration::from_secs(600))));
        queue.add(false, ["/b".into()].into_iter(), now);
        let pending = queue.pending.lock();
        assert!(pending.1.initial);
        assert!(pending.1.not_before.unwrap() >= now + Duration::from_secs(600));
    }

    #[test]
    fn repeated_changes_share_one_deadline_and_one_directory() {
        let queue = Queue::default();
        let due = Instant::now();
        queue.add(false, ["/a".into()].into_iter(), due);
        queue.add(false, ["/a".into(), "/b".into()].into_iter(), due + BATCH);
        assert_eq!(queue.pending.lock().0, Some(due));
        let batch = queue.next(due).unwrap();
        assert_eq!(batch.dirs, BTreeSet::from(["/a".into(), "/b".into()]));
        assert!(queue.pending.lock().0.is_none());
    }

    #[test]
    fn folder_refresh_installs_only_the_latest_version_and_new_descendants() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir_all(drive.0.join("A"))?;
        for name in ["A/a", "A/b", "ordinary"] {
            fs::write(drive.0.join(name), "original")?;
        }
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.pin(&drive, "/A")?;
        let mount = Mount::new(Box::new(Local(drive.0.clone())), cache, false, BATCH)?;
        let actions = Actions::new(&mount);
        let cache = &mount.cache;
        let blob = |path: &str| -> Result<String> {
            Ok(cache.lookup.lock().query_row(
                "SELECT blob FROM files WHERE path=?",
                [path],
                |r| r.get(0),
            )?)
        };
        let untouched = blob("/A/b")?;
        fs::write(drive.0.join("A/a"), "autosave")?;
        fs::write(drive.0.join("A/a"), "last save")?;
        fs::create_dir(drive.0.join("A/new"))?;
        fs::write(drive.0.join("A/new/note"), "new child")?;
        cache
            .db
            .lock()
            .execute("UPDATE directories SET checked=-1", [])?;
        let stop = AtomicBool::new(false);
        let mut work = changed("/A");
        work.dirs.insert("/".into());
        assert!(actions.refresh(&work, &stop)?.dirs.is_empty());
        let latest = blob("/A/a")?;
        assert_eq!(fs::read(cache.blobs.join(&latest))?, b"last save");
        assert_eq!(
            fs::read(cache.blobs.join(blob("/A/new/note")?))?,
            b"new child"
        );
        assert_eq!(untouched, blob("/A/b")?);
        assert!(blob("/ordinary").is_err());
        // The second batch can run entirely from local metadata.
        fs::rename(&drive.0, tmp.path().join("offline"))?;
        assert!(actions.refresh(&work, &stop)?.dirs.is_empty());
        assert_eq!(latest, blob("/A/a")?);
        Ok(())
    }

    #[test]
    fn incomplete_tree_keeps_siblings_and_resumes_after_a_busy_child() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir_all(drive.0.join("tree/sub"))?;
        for name in ["tree/a", "tree/b", "tree/sub/c"] {
            fs::write(drive.0.join(name), name)?;
        }
        let state = tmp.path().join("state");
        let stop = AtomicBool::new(false);
        {
            let mount = Mount::new(
                Box::new(Local(drive.0.clone())),
                Cache::open(&state, 0)?,
                false,
                BATCH,
            )?;
            let actions = Actions::new(&mount);
            let node = mount.index.lock().register("/tree/a".into());
            let reader = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
            assert!(actions.pin_checked("/tree", None, &stop, None).is_err());
            let cache = &mount.cache;
            assert!(cache.pin_progress.lock().is_none());
            // A failed manual pin schedules its own retry even with no delta.
            let pending = mount.pin_queue.pending.lock();
            assert!(pending.1.initial);
            assert!(pending.0.unwrap() <= Instant::now() + RETRY);
            drop(pending);
            assert!(cache.current_copy("/tree/b", &drive.list("/tree")?["b"])?);
            assert!(cache.current_copy("/tree/sub/c", &drive.list("/tree/sub")?["c"])?);
            assert!(
                cache
                    .lookup
                    .lock()
                    .prepare("SELECT 1 FROM pin_failures WHERE reason='busy'")?
                    .exists([])?
            );
            mount.finish(&node, reader, true)?;
        }
        let mount = Mount::new(
            Box::new(Local(drive.0.clone())),
            Cache::open(&state, 0)?,
            false,
            BATCH,
        )?;
        let actions = Actions::new(&mount);
        assert!(!actions.resume_pins(&stop)?);
        assert!(mount.cache.covered_by_pin("/tree/a")?);
        assert!(
            mount
                .cache
                .current_copy("/tree/a", &drive.list("/tree")?["a"])?
        );
        assert!(
            !mount
                .cache
                .lookup
                .lock()
                .prepare("SELECT 1 FROM pin_failures")?
                .exists([])?
        );
        // Delta can invalidate memory even when the persisted version is current.
        *mount.index.lock().paths["/tree"].listing.lock() = None;
        actions.pin_file("/tree/b", &drive.list("/tree")?["b"], &stop, Download::Pin)?;
        Ok(())
    }

    #[test]
    fn disk_full_storing_listing_stops_refresh_until_retry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir_all(drive.0.join("a"))?;
        fs::create_dir(drive.0.join("b"))?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.pin(&drive, "/")?;
        fs::write(drive.0.join("a/new"), "first")?;
        fs::write(drive.0.join("b/new"), "second")?;
        let second = drive.list("/b")?;
        cache.store_directory("/b", &second)?;
        let mount = Mount::new(Box::new(drive), cache, false, BATCH)?;
        let actions = Actions::new(&mount);
        let cache = &mount.cache;
        // Force a real SQLITE_FULL in the listing transaction only.
        cache.db.lock().execute_batch(
            "UPDATE directories SET checked=-1 WHERE path='/a';
             CREATE TABLE pressure_test(data BLOB);
             CREATE TEMP TRIGGER fill_on_listing BEFORE INSERT ON directories
             WHEN new.path='/a' BEGIN INSERT INTO pressure_test VALUES(zeroblob(1048576)); END;
             PRAGMA max_page_count=1;",
        )?;
        let mut work = changed("/a");
        work.dirs.insert("/b".into());
        let stop = AtomicBool::new(false);
        let err = actions
            .refresh(&work, &stop)
            .err()
            .expect("refresh must stop");
        assert!(Cache::allocation_failed(&err));
        assert!(cache.space_report()?.contains("Local space: deferred"));
        assert!(!cache.current_copy("/b/new", &second["new"])?);
        cache
            .db
            .lock()
            .execute_batch("PRAGMA max_page_count=100000; DROP TRIGGER fill_on_listing;")?;
        assert!(actions.refresh(&work, &stop)?.dirs.is_empty());
        assert!(cache.current_copy("/b/new", &second["new"])?);
        assert!(!cache.space_report()?.contains("Local space: deferred"));
        Ok(())
    }

    #[test]
    fn allocation_failure_stops_all_pin_selections_until_retry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?.with_free_percent(Some(10))?;
        cache.simulate_space(2000 << 20, 500 << 20);
        for name in ["a", "b", "c"] {
            fs::write(drive.0.join(name), "old")?;
        }
        cache.pin(&drive, "/c")?;
        cache
            .db
            .lock()
            .execute_batch("INSERT INTO pins VALUES('/a',0),('/b',0)")?;
        fs::write(drive.0.join("c"), "new version")?;
        let listing = drive.list("/")?;
        cache.store_directory("/", &listing)?;
        let mount = Mount::new(Box::new(drive), cache, false, BATCH)?;
        let actions = Actions::new(&mount);
        let work = Work {
            initial: true,
            ..Default::default()
        };
        let stop = AtomicBool::new(false);
        mount.cache.fail_next_download(libc::EDQUOT);
        assert!(actions.refresh(&work, &stop).is_err());
        for name in ["a", "b", "c"] {
            assert!(
                !mount
                    .cache
                    .current_copy(&format!("/{name}"), &listing[name])?
            );
        }
        actions.refresh(&work, &stop)?;
        for name in ["a", "b", "c"] {
            assert!(
                mount
                    .cache
                    .current_copy(&format!("/{name}"), &listing[name])?
            );
        }
        Ok(())
    }

    #[test]
    fn oversized_pin_defers_without_blocking_smaller_updates() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?.with_free_percent(Some(10))?;
        cache.simulate_space(2000 << 20, 500 << 20);
        for name in ["a", "b"] {
            fs::write(drive.0.join(name), "old")?;
            cache.pin(&drive, &format!("/{name}"))?;
        }
        fs::write(drive.0.join("a"), [0; 8192])?;
        fs::write(drive.0.join("b"), "updated")?;
        fs::write(drive.0.join("disposable"), [0; 4096])?;
        let listing = drive.list("/")?;
        cache.acquire(
            &drive,
            "/disposable",
            listing.get("disposable"),
            false,
            false,
        )?;
        cache.release("/disposable")?;
        cache.store_directory("/", &listing)?;
        let mount = Mount::new(Box::new(drive), cache, false, BATCH)?;
        mount.cache.simulate_space(2000 << 20, 200 << 20);
        let retry = Actions::new(&mount).refresh(&changed("/"), &AtomicBool::new(false))?;
        assert_eq!(retry.dirs, changed("/").dirs);
        assert!(!mount.cache.current_copy("/a", &listing["a"])?);
        assert!(mount.cache.current_copy("/b", &listing["b"])?);
        assert!(
            mount
                .cache
                .space_report()?
                .contains("Local space: deferred")
        );
        mount.cache.simulate_space(2000 << 20, 500 << 20);
        let node = mount.index.lock().register("/a".into());
        let reader = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
        Actions::new(&mount).refresh(&changed("/"), &AtomicBool::new(false))?;
        assert!(
            mount
                .cache
                .space_report()?
                .contains("Local space: deferred")
        );
        mount.finish(&node, reader, true)?;
        Actions::new(&mount).refresh(&changed("/"), &AtomicBool::new(false))?;
        assert!(mount.cache.current_copy("/a", &listing["a"])?);
        assert!(
            !mount
                .cache
                .space_report()?
                .contains("Local space: deferred")
        );
        Ok(())
    }

    #[test]
    fn refresh_keeps_unsynced_edits_and_ignores_incomplete_pins() -> Result<()> {
        use std::os::unix::fs::FileExt;
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("a"), "old")?;
        fs::write(drive.0.join("b"), "not pinned")?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.pin(&drive, "/a")?;
        cache
            .db
            .lock()
            .execute("INSERT INTO pins VALUES('/b',0)", [])?;
        let original = drive.list("/")?;
        let writer = cache.acquire(&drive, "/a", Some(&original["a"]), true, true)?;
        cache.start_edit("/a")?;
        writer.write_all_at(b"mine", 0)?;
        cache.enqueue("/a", &writer, None)?;
        cache.release("/a")?;
        fs::write(drive.0.join("a"), "theirs")?;
        let listing = drive.list("/")?;
        cache.store_directory("/", &listing)?;
        let mount = Mount::new(Box::new(drive), cache, true, BATCH)?;
        let actions = Actions::new(&mount);
        let retry = actions.refresh(&changed("/"), &AtomicBool::new(false))?;
        assert_eq!(retry.dirs, changed("/").dirs);
        let queued = mount.cache.queued("/a")?.unwrap();
        assert_eq!(fs::read(mount.cache.blobs.join(queued.blob))?, b"mine");
        assert!(!mount.cache.current_copy("/b", &listing["b"])?);
        Ok(())
    }

    #[test]
    fn startup_recovers_stale_file_but_defers_open_files_and_respects_unpin() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("a"), "v1")?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.pin(&drive, "/a")?;
        let mount = Mount::new(Box::new(Local(drive.0.clone())), cache, false, BATCH)?;
        let actions = Actions::new(&mount);
        let cache = &mount.cache;
        let node = mount.index.lock().register("/a".into());
        let reader = mount.begin(&node, fuser::OpenFlags(libc::O_RDONLY), false)?;
        fs::write(drive.0.join("a"), "updated")?;
        let listing = drive.list("/")?;
        cache.store_directory("/", &listing)?;
        *mount.index.lock().paths["/"].listing.lock() = None;
        let stop = AtomicBool::new(false);
        let startup = Work {
            initial: true,
            ..Work::default()
        };
        let retry = actions.refresh(&startup, &stop)?;
        assert_eq!(retry.dirs, changed("/").dirs);
        assert!(!cache.current_copy("/a", &listing["a"])?);
        mount.finish(&node, reader, true)?;
        assert!(actions.refresh(&retry, &stop)?.dirs.is_empty());
        assert!(cache.current_copy("/a", &listing["a"])?);
        fs::write(drive.0.join("a"), "another edit")?;
        let newer = drive.list("/")?;
        cache.store_directory("/", &newer)?;
        cache.remove_pin("/a")?;
        actions.refresh(&changed("/"), &stop)?;
        assert!(!cache.current_copy("/a", &newer["a"])?);
        assert!(!cache.covered_by_pin("/a")?);
        Ok(())
    }
}
