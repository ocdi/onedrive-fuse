use super::{Actions, AtomicBool, Instant, Item, Mutex, Ordering, Result, ensure};
use crate::{activity::PinProgress, drive::RetryAfter};
use std::thread;

pub(super) fn allocation_failed(err: &anyhow::Error) -> bool {
    crate::cache::Cache::allocation_failed(err)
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
    if allocation_failed(err) || err.is::<crate::cache::DownloadLimit>() {
        return "space";
    }
    if err.is::<RetryAfter>() || err.is::<reqwest::Error>() {
        return "network";
    }
    match err
        .downcast_ref::<std::io::Error>()
        .and_then(|e| e.raw_os_error())
    {
        Some(libc::ENETDOWN) => "network",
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
fn checked_actions_bind_to_the_selected_item_not_the_whole_drive() -> Result<()> {
    use crate::{
        cache::Cache,
        drive::{Drive, Local},
        fs::Mount,
    };
    use std::{fs, time::Duration};

    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("item"), "first")?;
    let drive = Local(root.clone());
    let listing = drive.list("/")?;
    let id = listing["item"].version.as_ref().unwrap().id.clone();
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        false,
        Duration::from_secs(60),
    )?;
    let actions = Actions::new(&mount);
    let run = |action| {
        actions.run(
            action,
            vec!["/item".into()],
            Some(vec![(id.clone(), false)]),
            &AtomicBool::new(false),
        )
    };
    mount.cache.store_directory("/", &listing)?;
    assert_eq!(run(super::Action::Pin)?.done, 1);
    assert!(
        mount
            .cache
            .remove_selected_pin("/item", "stale", false, false)
            .is_err()
    );
    mount.cache.store_directory("/other", &Default::default())?;
    assert_eq!(run(super::Action::Unpin)?.done, 1);
    // A stale cached file may have become a folder before the fresh pin lookup.
    fs::rename(root.join("item"), root.join("old"))?;
    fs::create_dir(root.join("item"))?;
    fs::write(root.join("item/child"), "second")?;
    assert_eq!(run(super::Action::Pin)?.skipped, 1);
    let replacement = Local(root.clone()).list("/")?;
    mount.cache.store_directory("/", &replacement)?;
    for action in [
        super::Action::Free,
        super::Action::Pin,
        super::Action::Unpin,
    ] {
        assert!(run(action).is_err());
    }
    let folder = replacement["item"].version.as_ref().unwrap().id.clone();
    fs::rename(root.join("item"), root.join("previous"))?;
    fs::create_dir(root.join("item"))?;
    fs::write(root.join("item/child"), "third")?;
    assert!(
        actions
            .run(
                super::Action::Free,
                vec!["/item".into()],
                Some(vec![(folder, true)]),
                &AtomicBool::new(false)
            )
            .is_err()
    );
    Ok(())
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
        None,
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
#[test]
fn checked_retry_finishes_an_already_downloaded_file() -> Result<()> {
    use crate::{
        cache::Cache,
        drive::{Drive, Local},
        fs::Mount,
    };
    use std::{fs, time::Duration};
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    fs::write(drive.0.join("file"), "saved")?;
    let listing = drive.list("/")?;
    let target = (listing["file"].version.as_ref().unwrap().id.clone(), false);
    let blob = {
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        cache.store_directory("/", &listing)?;
        let result = cache.pin_tree(
            "/file",
            |path, _| drive.list(path),
            None,
            Some(&target),
            |files| {
                cache.acquire(&drive, "/file", Some(&files[0].1), false, false)?;
                cache.release("/file")?;
                anyhow::bail!("interrupted before completing the pin")
            },
        );
        assert!(result.is_err());
        cache
            .db
            .lock()
            .query_row("SELECT blob FROM files WHERE path='/file'", [], |r| {
                r.get::<_, String>(0)
            })?
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&state, 0)?,
        false,
        Duration::from_secs(60),
    )?;
    let report = Actions::new(&mount).run(
        super::Action::Pin,
        vec!["/file".into()],
        Some(vec![target]),
        &AtomicBool::new(false),
    )?;
    assert_eq!(report.done, 1);
    assert!(
        mount
            .cache
            .db
            .lock()
            .prepare(
                "SELECT 1 FROM pins JOIN files USING(path)
        WHERE path='/file' AND complete=1 AND blob=?"
            )?
            .exists([blob])?
    );
    Ok(())
}

#[test]
fn interrupted_checked_walk_resumes_after_reopening_cache() -> Result<()> {
    use crate::{
        cache::Cache,
        drive::{Drive, Local},
        fs::Mount,
    };
    use std::{fs, time::Duration};
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir_all(drive.0.join("tree/nested"))?;
    fs::write(drive.0.join("tree/nested/file"), "original")?;
    let listing = drive.list("/")?;
    let target = (listing["tree"].version.as_ref().unwrap().id.clone(), true);
    {
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        cache.store_directory("/", &listing)?;
        let result = cache.pin_tree(
            "/tree",
            |path, _| {
                if path == "/tree/nested" {
                    return Err(crate::drive::error(libc::ENETDOWN));
                }
                drive.list(path)
            },
            None,
            Some(&target),
            |_| panic!("incomplete enumeration"),
        );
        assert!(result.is_err());
    }
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&state, 0)?,
        false,
        Duration::from_secs(60),
    )?;
    assert!(!Actions::new(&mount).resume_pins(&AtomicBool::new(false))?);
    assert!(
        mount
            .cache
            .db
            .lock()
            .prepare("SELECT 1 FROM pins WHERE complete=1 AND path='/tree'")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn checked_folder_pin_rejects_replacement_during_walk_and_resume() -> Result<()> {
    use crate::{
        cache::Cache,
        drive::{Drive, Local},
        fs::Mount,
    };
    use std::{fs, time::Duration};

    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    let tree = drive.0.join("tree");
    let moved = drive.0.join("moved");
    fs::create_dir_all(tree.join("nested"))?;
    fs::write(tree.join("nested/file"), "selected")?;
    let listing = drive.list("/")?;
    let target = (listing["tree"].version.as_ref().unwrap().id.clone(), true);
    let mount = Mount::new(
        Box::new(Local(drive.0.clone())),
        Cache::open(&tmp.path().join("state"), 0)?,
        false,
        Duration::from_secs(60),
    )?;
    let cache = &mount.cache;
    cache.store_directory("/", &listing)?;
    let replace = || -> Result<()> {
        fs::rename(&tree, &moved)?;
        fs::create_dir(&tree)?;
        fs::write(tree.join("other"), "replacement")?;
        Ok(())
    };
    let restore = || -> Result<()> {
        fs::remove_dir_all(&tree)?;
        fs::rename(&moved, &tree)?;
        Ok(())
    };
    let walk = |dir: &str, id: Option<&str>| {
        if dir == "/" {
            drive.list(dir)
        } else {
            Ok(drive.list_folder_id(dir, id.expect("folder identity"))?.0)
        }
    };
    let result = cache.pin_tree(
        "/tree",
        |dir, id| {
            if dir == "/tree" {
                replace()?;
            }
            walk(dir, id)
        },
        None,
        Some(&target),
        |_| panic!("replacement reached download"),
    );
    assert!(result.is_err());
    // Simulate a legacy invalidation and the old worker's resume query.
    cache.db.lock().execute("UPDATE pins SET complete=0", [])?;
    assert!(
        !cache
            .db
            .lock()
            .prepare("SELECT path,rowid FROM pins WHERE complete=0")?
            .exists([])?
    );
    assert!(Actions::new(&mount).resume_pins(&AtomicBool::new(false))?);
    assert!(
        cache
            .db
            .lock()
            .prepare("SELECT 1 FROM pins JOIN pin_targets USING(path) WHERE complete=2 AND id=?")?
            .exists([&target.0])?
    );
    restore()?;

    // Change the listing immediately before commit. A retry must retain
    // the original identity even though the path is still a folder.
    let result = cache.pin_tree("/tree", walk, None, Some(&target), |files| {
        assert_eq!(files[0].0, "/tree/nested/file");
        replace()?;
        cache.store_directory("/", &drive.list("/")?)
    });
    assert!(result.is_err());
    let actions = Actions::new(&mount);
    let stop = AtomicBool::new(false);
    let replacement = drive.list("/")?["tree"].version.clone().unwrap();
    for action in [super::Action::Unpin, super::Action::Pin] {
        let report = actions.run(
            action,
            vec!["/tree".into()],
            Some(vec![(replacement.id.clone(), true)]),
            &stop,
        )?;
        assert_eq!((report.done, report.skipped), (0, 1));
    }
    assert!(cache.remove_pin("/tree").is_err());
    let stats = Cache::stats(&tmp.path().join("state"))?;
    assert!(stats.contains("resume the original item") && !stats.contains("run cache pin again"));
    assert!(
        cache
            .pin(&drive, "/tree")
            .unwrap_err()
            .to_string()
            .contains("cache unpin")
    );
    assert!(actions.resume_pins(&stop)?);
    assert!(
        !cache
            .db
            .lock()
            .prepare("SELECT 1 FROM pins WHERE complete=1")?
            .exists([])?
    );
    restore()?;
    assert!(!actions.resume_pins(&stop)?);
    assert!(
        cache
            .db
            .lock()
            .prepare("SELECT 1 FROM pins WHERE complete=1")?
            .exists([])?
    );
    assert!(
        !cache
            .db
            .lock()
            .prepare("SELECT 1 FROM pin_targets")?
            .exists([])?
    );
    Ok(())
}

impl Actions {
    pub(super) fn pin_checked(
        &self,
        path: &str,
        resume: Option<i64>,
        stop: &AtomicBool,
        expected: Option<&super::Target>,
    ) -> Result<Outcome> {
        let relative = self.cache.relative(path)?;
        ensure!(
            !self.drive.offline()
                && !self.drive.disconnected()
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
                |dir, id| match id {
                    Some(id) => self.fetch(dir, start, stop, super::Fetch::PinFolder(id)),
                    None => self.list(dir, start, stop),
                },
                resume,
                expected,
                |files| {
                    self.download_pin(files, stop)?;
                    if let Some((id, true)) = expected {
                        self.drive.verify_folder_id(relative, id)?;
                    }
                    Ok(())
                },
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
                "INSERT OR REPLACE INTO pin_failures SELECT path,? FROM pins WHERE path=? AND rowid=? AND complete IN (0,2)",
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
                let result = self.pin_file(path, item, stop, super::Download::Pin);
                let mut progress = self.cache.pin_progress.lock();
                let progress = progress.as_mut().unwrap();
                match result {
                    Ok(()) => progress.ready += 1,
                    Err(err) => {
                        progress.failed += 1;
                        if reason(&err) == "network"
                            || allocation_failed(&err)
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
            .prepare("SELECT p.path,p.rowid,t.id,t.folder FROM pins p LEFT JOIN pin_targets t ON t.path=p.path
                WHERE (p.complete=0 AND t.id IS NULL) OR (p.complete=2 AND t.id IS NOT NULL) ORDER BY p.rowid")?
            .query_map([], |r| {
                let target = match r.get::<_, Option<String>>(2)? {
                    Some(id) => Some((id, r.get(3)?)),
                    None => None,
                };
                Ok((r.get::<_, String>(0)?, r.get(1)?, target))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut deferred = false;
        for (path, row, target) in pins {
            ensure!(!stop.load(Ordering::Acquire), "Stopping");
            if self.cache.relative(&path).is_err() {
                continue;
            }
            match self.pin_checked(&path, Some(row), stop, target.as_ref()) {
                Ok(Outcome::Complete) => {}
                Err(err)
                    if allocation_failed(&err)
                        || err.is::<RetryAfter>()
                        || err.is::<reqwest::Error>() =>
                {
                    return Err(err);
                }
                _ => deferred = true,
            }
        }
        Ok(deferred)
    }
}
