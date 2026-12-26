use super::{Actions, AtomicBool, Instant, Item, Mutex, Ordering, Result, ensure};
use crate::{activity::PinProgress, drive::RetryAfter};
use std::thread;

pub(super) fn allocation_failed(err: &anyhow::Error) -> bool {
    !err.is::<crate::cache::DownloadLimit>()
        && matches!(
            err.downcast_ref::<std::io::Error>()
                .and_then(|e| e.raw_os_error()),
            Some(libc::EDQUOT | libc::ENOSPC)
        )
}

#[test]
fn real_space_failures_stop_downloads_even_if_statvfs_has_room() {
    for code in [libc::ENOSPC, libc::EDQUOT] {
        assert!(allocation_failed(
            &std::io::Error::from_raw_os_error(code).into()
        ));
    }
    let denied = anyhow::Error::from(std::io::Error::from_raw_os_error(libc::ENOSPC))
        .context(crate::cache::DownloadLimit);
    assert!(!allocation_failed(&denied));
}

// Only fixed categories reach the queue. Graph errors may contain private URLs.
fn reason(err: &anyhow::Error) -> &'static str {
    if err.is::<RetryAfter>() || err.is::<reqwest::Error>() {
        return "network";
    }
    match err
        .downcast_ref::<std::io::Error>()
        .and_then(|e| e.raw_os_error())
    {
        Some(libc::ENOSPC | libc::EDQUOT) => "space",
        Some(libc::EBUSY) => "busy",
        _ => match err.to_string().as_str() {
            "Busy" | "In use" | "Listing busy" => "busy",
            "File changed during pin" | "Listing changed" | "Folder changed" => "changed",
            "Insufficient local space for download." => "space",
            _ => "other",
        },
    }
}

pub(super) enum Outcome {
    Complete,
    Running,
    Busy,
}

#[test]
fn repinning_during_resume_reports_progress_without_restarting() -> Result<()> {
    use crate::{activity::PinProgress, cache::Cache, drive::Local, fs::Mount};
    use std::time::Duration;

    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    std::fs::create_dir(&drive.0)?;
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        false,
        Duration::from_secs(1),
    )?;
    let actions = Actions::new(&mount);
    *mount.cache.pin_progress.lock() = Some(PinProgress {
        path: "/tree".into(),
        row: 7,
        ready: 38,
        total: 100,
        failed: 0,
    });
    let reply = actions.run(
        super::Action::Pin,
        vec!["/tree".into(), "/tree/sub".into()],
        &AtomicBool::new(false),
    )?;
    assert_eq!(
        (reply.running, reply.busy, reply.done, reply.skipped),
        (1, 1, 0, 0)
    );
    assert!(!serde_json::to_string(&reply)?.contains("tree"));
    let active = mount.cache.pin_progress.lock();
    let p = active.as_ref().unwrap();
    assert_eq!((p.row, p.ready, p.total, p.failed), (7, 38, 100, 0));
    Ok(())
}
impl Actions {
    pub(super) fn pin(
        &self,
        path: &str,
        resume: Option<i64>,
        stop: &AtomicBool,
    ) -> Result<Outcome> {
        let relative = self.cache.relative(path)?;
        ensure!(
            !self.drive.offline()
                && !self.cache.local_only(path)?
                && !self.shared.as_ref().is_some_and(|s| s.protected(relative)),
            "Unavailable"
        );
        {
            let mut active = self.cache.pin_progress.lock();
            if let Some(current) = active.as_ref() {
                return Ok(if current.path == path {
                    Outcome::Running
                } else {
                    Outcome::Busy
                });
            }
            *active = Some(PinProgress {
                path: path.to_owned(),
                row: resume.unwrap_or_default(),
                ..Default::default()
            });
        }
        let _downloading = self.cache.downloads.start(path);
        let start = Instant::now();
        let result = self.cache.require_clean(path).and_then(|_| {
            self.cache.pin_tree(
                relative,
                |dir| self.list(dir, start, stop),
                resume,
                |files| self.download_pin(files, stop),
            )
        });
        let progress = self.cache.pin_progress.lock().take().unwrap();
        if let Err(err) = &result {
            let category = reason(err);
            event!(
                "pin incomplete ready={} total={} failed={} reason={category}",
                progress.ready,
                progress.total,
                progress.failed
            );
            self.cache.db.lock().execute(
                "INSERT OR REPLACE INTO pin_failures SELECT path,? FROM pins WHERE path=? AND rowid=? AND complete=0",
                rusqlite::params![category,path,progress.row])?;
            if resume.is_none() {
                self.pin_queue
                    .retry(err.downcast_ref::<crate::drive::RetryAfter>());
            }
        }
        result.map(|_| Outcome::Complete)
    }

    fn download_pin(&self, files: &[(String, Item)], stop: &AtomicBool) -> Result<()> {
        self.cache.pin_progress.lock().as_mut().unwrap().total = files.len();
        // Keep foreground reads independent. Only two transfers, and serialize
        // large downloads so their disk space checks don't race each other.
        let pending = Mutex::new(files.iter());
        let large = Mutex::new(());
        let halted = AtomicBool::new(false);
        let first_error = Mutex::new(None);
        let worker = || -> Result<()> {
            while !halted.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
                let Some((path, item)) = pending.lock().next() else {
                    break;
                };
                let _large = (item.size >= 1024 * 1024).then(|| large.lock());
                if halted.load(Ordering::Acquire) {
                    break;
                }
                let result = self.pin_file(path, item, stop, false);
                let mut progress = self.cache.pin_progress.lock();
                let progress = progress.as_mut().unwrap();
                match result {
                    Ok(()) => progress.ready += 1,
                    Err(err) => {
                        progress.failed += 1;
                        if reason(&err) == "network"
                            || allocation_failed(&err)
                            || (reason(&err) == "space" && !self.cache.download_room()?)
                            || err.to_string() == "Pin removed"
                        {
                            halted.store(true, Ordering::Release);
                            return Err(err);
                        }
                        first_error.lock().get_or_insert(err);
                    }
                }
            }
            Ok(())
        };
        thread::scope(|scope| -> Result<()> {
            let other = (files.len() > 1).then(|| scope.spawn(worker));
            let result = worker();
            if let Some(other) = other {
                other.join().unwrap()?;
            }
            result
        })?;
        if let Some(err) = first_error.into_inner() {
            return Err(err);
        }
        ensure!(
            self.cache.pin_progress.lock().as_ref().unwrap().ready == files.len(),
            "Incomplete download"
        );
        Ok(())
    }

    pub(super) fn resume_pins(&self, stop: &AtomicBool) -> Result<bool> {
        let pins = self
            .cache
            .lookup
            .lock()
            .prepare("SELECT path,rowid FROM pins WHERE complete=0 ORDER BY rowid")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut deferred = false;
        for (path, row) in pins {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            if self.cache.relative(&path).is_err() {
                continue;
            }
            match self.pin(&path, Some(row), stop) {
                Ok(Outcome::Complete) => {}
                Err(err) if err.is::<RetryAfter>() || err.is::<reqwest::Error>() => {
                    return Err(err);
                }
                _ => deferred = true,
            }
        }
        Ok(deferred)
    }
}
