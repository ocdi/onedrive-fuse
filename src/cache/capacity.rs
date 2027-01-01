//! Admission control for the filesystem containing the cache. Never hold
//! the accounting lock across I/O to Graph, eviction, or an actual write.
use super::Cache;
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use std::{
    fs::File,
    sync::{Arc, Weak, atomic::Ordering::Relaxed},
    time::Instant,
};

const MIB: u64 = 1024 * 1024;

/// A verified, optional download waiting for an open reader to close.
pub(crate) trait DiscardUpdate: Send + Sync {
    fn discard(&self) -> Option<u64>;
}

#[derive(Debug)]
pub(crate) struct DownloadLimit;

impl std::fmt::Display for DownloadLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Insufficient local space for download.")
    }
}

#[derive(Default)]
pub(super) struct Capacity {
    percent: Option<u8>,
    active: Mutex<Vec<Weak<Reservation>>>,
    updates: Mutex<Vec<Weak<dyn DiscardUpdate>>>,
    pub(super) eviction: Mutex<()>,
    save_denied: Mutex<Option<Instant>>,
    insufficient: Mutex<Option<(Instant, u64)>>,
    #[cfg(test)]
    pub(super) held_blob: Mutex<Option<String>>,
    #[cfg(test)]
    pub(crate) fail_download: Mutex<Option<i32>>,
    #[cfg(test)]
    pub(super) fail_working_copy: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(super) fail_revision_sync: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(super) simulated: Mutex<Option<(u64, u64)>>,
}

pub(crate) struct Reservation {
    bytes: u64,
    // Count only the unwritten part of a long transfer. The filesystem
    // already accounts for the blocks written by the downloader.
    staged: Option<File>,
}

struct Space {
    total: u64,
    available: u64,
    target: u64,
    reserve: u64,
}

impl Cache {
    pub(crate) fn track_update(&self, update: Arc<dyn DiscardUpdate>) {
        let mut updates = self.capacity.updates.lock();
        updates.retain(|entry| entry.strong_count() != 0);
        updates.push(Arc::downgrade(&update));
    }

    fn discard_update(&self) -> bool {
        // Pop without holding the registry lock across filesystem I/O.
        loop {
            let Some(entry) = self.capacity.updates.lock().pop() else {
                return false;
            };
            if let Some(_bytes) = entry.upgrade().and_then(|update| update.discard()) {
                #[cfg(test)]
                if let Some((total, free)) = self.capacity.simulated.lock().as_mut() {
                    *free = free
                        .saturating_add(_bytes.div_ceil(4096) * 4096)
                        .min(*total);
                }
                return true;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn deny_next_revision_sync(&self) {
        self.capacity
            .fail_revision_sync
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn write_span(offset: u64, len: usize) -> u64 {
        (offset % 4096).saturating_add(len as u64)
    }

    #[cfg(test)]
    pub(crate) fn simulate_space(&self, total: u64, free: u64) {
        *self.capacity.simulated.lock() = Some((total, free));
    }

    pub fn with_free_percent(mut self, percent: Option<u8>) -> Result<Self> {
        if let Some(p) = percent {
            ensure!((1..=99).contains(&p), "Free space must be 1–99 percent");
            self.limit = i64::MAX as u64;
            self.capacity.percent = Some(p);
        }
        Ok(self)
    }

    fn space(&self, active: &mut Vec<Weak<Reservation>>) -> Result<Space> {
        let mut pending = 0u64;
        active.retain(|entry| {
            let Some(entry) = entry.upgrade() else {
                return false;
            };
            let written = entry
                .staged
                .as_ref()
                .and_then(|file| file.metadata().ok())
                .map_or(0, |m| m.len());
            pending = pending.saturating_add(entry.bytes.saturating_sub(written));
            true
        });
        let (total, free) = crate::drive::space(&self.blobs)?;
        #[cfg(test)]
        let (total, free) = self.capacity.simulated.lock().unwrap_or((total, free));
        let reserve = (64 * MIB).min(total / 16);
        let target = self
            .capacity
            .percent
            .map_or(0, |p| {
                (u128::from(total) * u128::from(p)).div_ceil(100) as u64
            })
            .max(reserve + (16 * MIB).min(total / 64));
        Ok(Space {
            total,
            available: free.saturating_sub(pending),
            target,
            reserve,
        })
    }

    pub(crate) fn writable_bytes(&self) -> Result<u64> {
        let space = self.space(&mut self.capacity.active.lock())?;
        Ok(space.available.saturating_sub(space.reserve))
    }

    pub(crate) fn pressure(&self) -> Result<u64> {
        let space = self.space(&mut self.capacity.active.lock())?;
        Ok(space.target.saturating_sub(space.available))
    }

    pub(crate) fn download_headroom(&self) -> Result<u64> {
        let space = self.space(&mut self.capacity.active.lock())?;
        Ok(space.available.saturating_sub(space.target))
    }

    pub(crate) fn allocation_failed(err: &anyhow::Error) -> bool {
        if err.is::<crate::graph::RemoteFull>() || err.is::<DownloadLimit>() {
            return false;
        }
        matches!(
            err.downcast_ref::<std::io::Error>()
                .and_then(|e| e.raw_os_error()),
            Some(libc::ENOSPC | libc::EDQUOT)
        ) || err
            .downcast_ref::<rusqlite::Error>()
            .and_then(|e| e.sqlite_error_code())
            == Some(rusqlite::ErrorCode::DiskFull)
    }

    pub(crate) fn record_save_error(&self, err: &anyhow::Error) {
        if Self::allocation_failed(err) {
            *self.capacity.save_denied.lock() = Some(Instant::now());
        }
    }

    pub(crate) fn space_report(&self) -> Result<String> {
        let s = self.space(&mut self.capacity.active.lock())?;
        let mode = self.capacity.percent.map_or_else(
            || format!("{} MiB limit", self.limit / MIB),
            |p| format!("keep {p}% free"),
        );
        // Oversized pins report their own queue errors. Only a denied save
        // needs to elevate the warning above the current pressure level.
        let denied = self
            .capacity
            .save_denied
            .lock()
            .filter(|at| at.elapsed().as_secs() < 30);
        let warning = if s.available <= s.reserve || denied.is_some() {
            "Local space: critical\n"
        } else if s.available <= s.target {
            "Local space: low\n"
        } else {
            ""
        };
        let stale = if self.deferred_space.lock().is_empty() {
            ""
        } else {
            "Local space: deferred\n"
        };
        Ok(format!(
            "Local cache: {mode}, {} MiB available, {} MiB reserved for recovery\n{warning}{stale}",
            s.available / MIB,
            s.reserve / MIB
        ))
    }

    pub(crate) fn reserve_save(&self, bytes: u64) -> Result<Arc<Reservation>> {
        self.reserve(bytes, true, None)
    }

    pub(crate) fn reserve(
        &self,
        bytes: u64,
        save: bool,
        staged: Option<&File>,
    ) -> Result<Arc<Reservation>> {
        self.reserve_with_reclaim(bytes, save, staged, true)
    }

    pub(super) fn reserve_with_reclaim(
        &self,
        bytes: u64,
        save: bool,
        staged: Option<&File>,
        reclaim: bool,
    ) -> Result<Arc<Reservation>> {
        #[cfg(test)]
        if !save
            && staged.is_some()
            && let Some(code) = self.capacity.fail_download.lock().take()
        {
            return Err(std::io::Error::from_raw_os_error(code).into());
        }
        let bytes = bytes.max(1).saturating_add(4095) & !4095;
        let mut eviction = None;
        let mut exhausted = false;
        let mut checked = false;
        loop {
            let mut active = self.capacity.active.lock();
            let s = self.space(&mut active)?;
            let floor = if save { s.reserve } else { s.target };
            let deficit = floor.saturating_add(bytes).saturating_sub(s.available);
            if deficit == 0 {
                let token = Arc::new(Reservation {
                    bytes,
                    staged: staged.map(File::try_clone).transpose()?,
                });
                active.push(Arc::downgrade(&token));
                return Ok(token);
            }
            drop(active);
            if !reclaim || exhausted || bytes > s.total.saturating_sub(floor) {
                if save {
                    *self.capacity.save_denied.lock() = Some(Instant::now());
                }
                let error = std::io::Error::from_raw_os_error(libc::ENOSPC);
                return if save {
                    Err(error).context("Low local disk space: preserving recovery space")
                } else {
                    Err(error).context(DownloadLimit)
                };
            }
            let preview = !save && staged.is_none();
            if eviction.is_none() {
                // Recompute the deficit after another reclaimer finishes.
                eviction = if preview {
                    self.capacity.eviction.try_lock()
                } else {
                    Some(self.capacity.eviction.lock())
                };
                exhausted = eviction.is_none();
                continue;
            }
            // Saves take priority over speculative replacements. Recheck
            // actual free space after each unlink before touching the LRU.
            if save && self.discard_update() {
                continue;
            }
            if !save && !preview && !checked {
                // Avoid flushing unrelated previews for a pin that cannot
                // fit even after reclaiming all eligible blocks.
                // Reuse negative estimates briefly across a folder of large
                // pins. Never admit a request from a cached estimate.
                if self
                    .capacity
                    .insufficient
                    .lock()
                    .is_some_and(|(at, bytes)| at.elapsed().as_secs() == 0 && bytes < deficit)
                {
                    exhausted = true;
                    continue;
                }
                let reclaimable: f64 = self.db.lock().query_row(
                    "SELECT total(((size+4095)/4096)*4096) FROM
                     (SELECT size FROM disposable_files UNION ALL SELECT size FROM disposable_ranges)",
                    [], |r|r.get(0))?;
                checked = true;
                exhausted = reclaimable < deficit as f64;
                if exhausted {
                    *self.capacity.insufficient.lock() = Some((Instant::now(), reclaimable as u64));
                }
                continue;
            }
            // Unlinked reader windows can still own their blocks. Continue
            // while candidates remain, rechecking actual space each batch.
            let protect = !save && self.staged_updates.load(Relaxed) > 0;
            exhausted = self.remove_batch(deficit, true, protect)?.is_none() || preview;
            eviction.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache::Window,
        drive::{Drive, Local},
    };
    use std::{fs, io::Write};

    const TOTAL: u64 = 2000 * MIB;

    #[test]
    fn fixed_budget_counts_ranges_and_staging_but_excludes_pinned_copies() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 12)?;
        cache.db.lock().execute_batch(
            "INSERT INTO files(path,parent,blob,size,touched,state,pinned) VALUES
                ('/a','/','a',4,1,'clean',0),('/b','/','b',3,1,'clean',0);
             INSERT INTO ranges(path,id,etag,start,size,blob,touched,total)
                VALUES('/r','id','tag',0,5,'r',1,10);",
        )?;
        assert_eq!(cache.excess_bytes(0)?, 0);
        assert_eq!(cache.excess_bytes(1)?, 1);
        cache
            .db
            .lock()
            .execute("INSERT INTO pins VALUES('/b',1)", [])?;
        assert_eq!(cache.excess_bytes(3)?, 0);
        assert_eq!(cache.excess_bytes(4)?, 1);
        Ok(())
    }

    #[test]
    fn unaligned_write_reserves_both_blocks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.simulate_space(TOTAL, 64 * MIB + 4096);
        assert!(cache.reserve_save(Cache::write_span(4096, 4096)).is_ok());
        assert!(cache.reserve_save(Cache::write_span(4097, 4096)).is_err());
        Ok(())
    }

    #[test]
    fn allocation_failures_warn_even_with_healthy_statvfs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        for code in [libc::EDQUOT, libc::ENOSPC] {
            let cache = Cache::open(&tmp.path().join("state"), 0)?;
            cache.simulate_space(TOTAL, TOTAL);
            cache.record_save_error(&std::io::Error::from_raw_os_error(code).into());
            assert!(cache.space_report()?.contains("Local space: critical"));
        }
        Ok(())
    }

    #[test]
    fn retained_windows_are_bounded_and_release_their_budget() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("preview"), vec![42; 256 * 1024])?;
        let listing = drive.list("/")?;
        for percent in [None, Some(10)] {
            let cache = Cache::open(&tmp.path().join("state"), 0)?.with_free_percent(percent)?;
            cache.bind(&drive)?;
            cache.simulate_space(TOTAL, 200 * MIB);
            let mut windows = Vec::new();
            for _ in 0..130 {
                let mut window = Window::default();
                let mut out = [0; 1];
                cache.read_range(
                    &drive,
                    "/preview",
                    &listing["preview"],
                    &mut window,
                    0,
                    &mut out,
                )?;
                assert_eq!(out, [42]);
                windows.push(window);
            }
            assert_eq!(windows.iter().filter(|w| w.current.is_some()).count(), 128);
            drop(windows);
            assert_eq!(
                cache
                    .preview_bytes
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );
        }
        Ok(())
    }

    #[test]
    fn restart_finishes_only_recorded_evictions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        fs::write(cache.blobs.join("evicted"), "clean")?;
        fs::write(cache.blobs.join("unknown"), "unidentified")?;
        cache
            .db
            .lock()
            .execute_batch("INSERT INTO evicted_blobs VALUES('evicted'),('already-gone')")?;
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        assert!(!cache.blobs.join("evicted").exists());
        assert!(cache.blobs.join("unknown").exists());
        assert!(
            !cache
                .db
                .lock()
                .prepare("SELECT 1 FROM evicted_blobs")?
                .exists([])?
        );
        Ok(())
    }

    #[test]
    fn open_range_and_small_files_use_actual_space_between_batches() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        for name in ["preview", "a", "b", "c"] {
            fs::write(drive.0.join(name), [42])?;
        }
        let cache = Cache::open(&tmp.path().join("state"), 0)?.with_free_percent(Some(10))?;
        cache.simulate_space(TOTAL, TOTAL);
        cache.bind(&drive)?;
        let listing = drive.list("/")?;
        let mut window = Window::default();
        cache.read_range(
            &drive,
            "/preview",
            &listing["preview"],
            &mut window,
            0,
            &mut [0],
        )?;
        *cache.capacity.held_blob.lock() = Some(cache.db.lock().query_row(
            "SELECT blob FROM ranges",
            [],
            |r| r.get(0),
        )?);
        cache.db.lock().execute("UPDATE ranges SET touched=0", [])?;
        for name in ["a", "b", "c"] {
            let path = format!("/{name}");
            cache.acquire(&drive, &path, listing.get(name), false, false)?;
            cache.release(&path)?;
        }
        let count = || -> Result<usize> { Ok(fs::read_dir(&cache.blobs)?.count()) };
        assert!(
            cache
                .reserve(TOTAL, false, Some(&tempfile::tempfile()?))
                .is_err()
        );
        assert_eq!(count()?, 4);
        assert!(!cache.space_report()?.contains("Local space: low"));
        cache.simulate_space(TOTAL, 500 * MIB);
        assert!(
            cache
                .reserve(1000 * MIB, false, Some(&tempfile::tempfile()?))
                .is_err()
        );
        assert_eq!(count()?, 4);
        cache.simulate_space(TOTAL, 64 * MIB);
        let save = cache.reserve_save(4096)?;
        assert_eq!(count()?, 2);
        drop(save);
        cache.simulate_space(TOTAL, 200 * MIB - 4096);
        std::thread::scope(|scope| -> Result<()> {
            let other = scope.spawn(|| cache.evict());
            cache.evict()?;
            other.join().unwrap()
        })?;
        assert_eq!(count()?, 1);
        Ok(())
    }

    #[test]
    fn save_reclaims_more_than_one_batch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        for n in 0..35 {
            fs::write(drive.0.join(n.to_string()), [0; 4096])?;
        }
        let cache = Cache::open(&tmp.path().join("state"), 0)?.with_free_percent(Some(10))?;
        cache.simulate_space(TOTAL, TOTAL);
        cache.bind(&drive)?;
        for (name, item) in drive.list("/")? {
            let path = format!("/{name}");
            cache.acquire(&drive, &path, Some(&item), false, false)?;
            cache.release(&path)?;
        }
        cache.simulate_space(TOTAL, 64 * MIB);
        let _save = cache.reserve_save(34 * 4096)?;
        assert_eq!(fs::read_dir(&cache.blobs)?.count(), 1);
        Ok(())
    }

    #[test]
    fn simultaneous_downloads_reserve_room_but_saves_have_priority() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?.with_free_percent(Some(10))?;
        cache.simulate_space(TOTAL, 240 * MIB);
        let file = tempfile::tempfile()?;
        let first = cache.reserve(40 * MIB, false, Some(&file))?;
        assert!(cache.reserve(1, false, None).is_err());
        let save = cache.reserve_save(136 * MIB)?;
        assert_eq!(cache.writable_bytes()?, 0);
        let e = cache.reserve_save(1).err().unwrap();
        assert_eq!(
            e.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
            Some(libc::ENOSPC)
        );
        assert!(cache.space_report()?.contains("Local space: critical"));
        drop((first, save));
        assert_eq!(cache.writable_bytes()?, 176 * MIB);
        assert!(cache.reserve(40 * MIB, false, None).is_ok());
        Ok(())
    }

    #[test]
    fn pressure_reclaims_oldest_clean_data_and_keeps_protected_copies() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        for name in ["old", "new", "open", "pin", "preview"] {
            fs::write(drive.0.join(name), vec![42; 4096])?;
        }
        let cache = Cache::open(&tmp.path().join("state"), 0)?.with_free_percent(Some(10))?;
        cache.simulate_space(TOTAL, TOTAL);
        cache.bind(&drive)?;
        let listing = drive.list("/")?;
        for name in ["old", "new"] {
            let path = format!("/{name}");
            cache.acquire(&drive, &path, listing.get(name), false, false)?;
            cache.release(&path)?;
        }
        let _open = cache.acquire(&drive, "/open", listing.get("open"), false, false)?;
        cache.pin(&drive, "/pin")?;
        let mut file = cache.acquire(&drive, "/edit", None, true, true)?;
        file.write_all(b"unsynced")?;
        cache.enqueue("/edit", &file, None)?;
        cache.release("/edit")?;
        let key = |path| -> Result<bool> { Ok(Cache::get(&cache.db.lock(), path)?.is_some()) };
        cache.simulate_space(TOTAL, 200 * MIB);
        let token = cache.reserve(4096, false, None)?;
        assert!(!key("/old")? && key("/new")?);
        drop(token);
        cache.simulate_space(TOTAL, 120 * MIB);
        cache.evict()?;
        assert!(!key("/new")? && key("/open")? && key("/pin")?);
        assert_eq!(
            fs::read(cache.blobs.join(cache.queued("/edit")?.unwrap().blob))?,
            b"unsynced"
        );
        let mut out = [0; 10];
        cache.read_range(
            &drive,
            "/preview",
            &listing["preview"],
            &mut Window::default(),
            0,
            &mut out,
        )?;
        assert_eq!(out, [42; 10]);
        assert!(
            !cache
                .db
                .lock()
                .prepare("SELECT 1 FROM ranges")?
                .exists([])?
        );
        assert!(cache.pin(&drive, "/preview").is_err());
        assert!(!key("/preview")?);
        assert!(cache.space_report()?.contains("Local space: low"));
        assert!(cache.reserve_save(1024).is_ok());
        cache.simulate_space(TOTAL, 300 * MIB);
        cache.pin(&drive, "/preview")?;
        assert!(key("/preview")?);
        Ok(())
    }
}
