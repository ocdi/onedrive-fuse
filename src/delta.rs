//! Track the part of the drive the user has browsed. A complete delta round
//! expires affected snapshots; the next lookup reloads them through /children.
use crate::{
    cache::Cache,
    drive::{Change, DeltaPage, Drive},
};
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub(crate) struct Batch {
    changes: HashMap<String, Change>,
    cursor: String,
    reset: bool,
}

fn collect(
    mut fetch: impl FnMut(Option<&str>) -> Result<DeltaPage>,
    mut cursor: Option<String>,
    stop: &mpsc::Receiver<()>,
) -> Result<Batch> {
    let mut reset = cursor.is_none();
    let mut changes = HashMap::new();
    let mut seen = HashSet::new();
    loop {
        ensure!(
            matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "Stopping"
        );
        let page = match fetch(cursor.as_deref()) {
            Err(e)
                if !reset
                    && e.downcast_ref::<std::io::Error>()
                        .and_then(|e| e.raw_os_error())
                        == Some(libc::ESTALE) =>
            {
                // The old token expired. Establish a new baseline and discard
                // every cached listing atomically with saving that baseline.
                reset = true;
                cursor = None;
                changes.clear();
                seen.clear();
                continue;
            }
            other => other?,
        };
        for change in page.changes {
            changes.insert(change.id.clone(), change);
        }
        if !page.more {
            return Ok(Batch {
                changes,
                cursor: page.link,
                reset,
            });
        }
        ensure!(seen.insert(page.link.clone()), "Repeated Graph delta page");
        cursor = Some(page.link);
    }
}

impl Cache {
    fn cursor(&self) -> Result<Option<String>> {
        Ok(self
            .lookup
            .lock()
            .query_row("SELECT link FROM delta", [], |r| r.get(0))
            .optional()?)
    }

    pub(crate) fn apply_delta(&self, root: &str, batch: Batch) -> Result<HashSet<String>> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let mut dirty = HashSet::new();
        if batch.reset || batch.changes.contains_key(root) {
            // A new baseline or a change to the drive root affects all views.
            dirty = tx
                .prepare("SELECT path FROM directories")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
        } else {
            let mut members = tx.prepare("SELECT parent,name,folder FROM members WHERE id=?")?;
            // A directly mounted folder and its ancestors need not appear
            // in a previously browsed listing. Keep tracking them even when
            // this poll runs from a different mount of the same drive.
            let mut roots = tx.prepare("SELECT path FROM folder_roots WHERE id=?")?;
            let mut descendants =
                tx.prepare("SELECT path FROM directories WHERE instr(path, ? || '/')=1")?;
            for change in batch.changes.values() {
                let mut parents = HashSet::new();
                if let Some(id) = &change.parent {
                    if id == root {
                        parents.insert("/".to_owned());
                    }
                    for row in roots.query_map([id], |r| r.get::<_, String>(0))? {
                        parents.insert(row?);
                    }
                    for row in members.query_map([id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })? {
                        let (parent, name) = row?;
                        parents.insert(format!("{}/{name}", parent.trim_end_matches('/')));
                    }
                }
                let direct = roots
                    .query_map([&change.id], |r| r.get::<_, String>(0))?
                    .map(|row| {
                        row.map(|path| {
                            let (parent, name) = crate::drive::split(&path);
                            (parent.to_owned(), name.to_owned(), true)
                        })
                    });
                for row in members
                    .query_map([&change.id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, bool>(2)?,
                        ))
                    })?
                    .chain(direct)
                {
                    let (parent, name, folder) = row?;
                    if folder {
                        let path = format!("{}/{name}", parent.trim_end_matches('/'));
                        if !parents.contains(&parent) || change.name.as_ref() != Some(&name) {
                            for child in
                                descendants.query_map([&path], |r| r.get::<_, String>(0))?
                            {
                                dirty.insert(child?);
                            }
                        }
                        dirty.insert(path);
                    }
                    dirty.insert(parent);
                }
                dirty.extend(parents);
            }
        }
        for path in &dirty {
            tx.execute(
                "UPDATE directories SET checked=-1 WHERE path=? AND checked>=0",
                [path],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO delta VALUES(1,?,unixepoch())",
            params![batch.cursor],
        )?;
        tx.commit()?;
        event!(
            "delta complete changes={} invalidated={} reset={}",
            batch.changes.len(),
            dirty.len(),
            batch.reset
        );
        Ok(dirty)
    }
}

pub(crate) struct Worker {
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
    healthy: Arc<AtomicBool>,
}

impl Worker {
    pub fn start(
        drive: Arc<dyn Drive>,
        cache: Arc<Cache>,
        interval: Duration,
        apply: impl Fn(&str, Batch) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let (stop, rx) = mpsc::channel();
        let healthy = Arc::new(AtomicBool::new(cache.cursor()?.is_some()));
        let active = healthy.clone();
        let worker = thread::Builder::new()
            .name("onedrive-delta".into())
            .spawn(move || {
                let mut root = None;
                loop {
                    let result = (|| -> Result<bool> {
                        if root.is_none() {
                            root = drive.delta_root()?;
                        }
                        let Some(root) = &root else {
                            return Ok(false);
                        };
                        let batch = collect(|link| drive.delta_page(link), cache.cursor()?, &rx)?;
                        apply(root, batch)?;
                        Ok(true)
                    })();
                    if matches!(result, Ok(false)) {
                        return;
                    }
                    active.store(result.is_ok(), Ordering::Release);
                    if result.is_err() {
                        event!("delta poll failed; falling back to metadata TTL");
                    }
                    if !matches!(
                        rx.recv_timeout(interval),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        return;
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            worker: Some(worker),
            healthy,
        })
    }

    pub fn healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.take();
        if self.worker.take().unwrap().join().is_err() {
            event!("delta worker stopped unexpectedly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{Local, error};
    use std::fs;

    fn page(id: &str, parent: Option<&str>, more: bool) -> DeltaPage {
        DeltaPage {
            changes: vec![Change {
                id: id.into(),
                name: None,
                parent: parent.map(String::from),
            }],
            link: if more { "next" } else { "done" }.into(),
            more,
        }
    }

    #[test]
    fn paged_changes_invalidate_both_parents_and_keep_unsynced_data() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        for folder in ["a/sub", "b", "untouched"] {
            fs::create_dir_all(drive.0.join(folder))?;
        }
        fs::write(drive.0.join("a/note"), "text")?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        for path in ["/", "/a", "/a/sub", "/b", "/untouched"] {
            cache.store_directory(path, &drive.list(path)?)?;
        }
        let file = cache.acquire(&drive, "/a/new", None, false, true)?;
        cache.enqueue("/a/new", &file, None)?;
        cache.queue_folder("/a/copy")?;
        let folders = drive.list("/")?;
        let children = drive.list("/a")?;
        let id = &children["note"].version.as_ref().unwrap().id;
        let (_tx, rx) = mpsc::channel();
        let batch = collect(
            |link| match link {
                Some("start") => Ok(page(id, Some("root"), true)),
                Some("next") => Ok(page(
                    id,
                    Some(&folders["b"].version.as_ref().unwrap().id),
                    false,
                )),
                _ => unreachable!(),
            },
            Some("start".into()),
            &rx,
        )?;
        assert_eq!(
            cache.apply_delta("root", batch)?,
            HashSet::from(["/a".into(), "/b".into()])
        );
        let deleted = collect(
            |_| {
                Ok(page(
                    &folders["a"].version.as_ref().unwrap().id,
                    None,
                    false,
                ))
            },
            cache.cursor()?,
            &rx,
        )?;
        let dirty = cache.apply_delta("root", deleted)?;
        assert!(dirty.contains("/a/sub") && dirty.contains("/"));
        assert!(cache.directory("/untouched", Duration::MAX)?.is_some());
        assert!(cache.queued("/a/new")?.is_some());
        assert!(cache.unsynced("/a/copy")?.unwrap().folder);
        drop(cache);
        assert_eq!(Cache::open(&state, 0)?.cursor()?.as_deref(), Some("done"));
        Ok(())
    }

    #[test]
    fn folder_binding_ignores_unrelated_items_and_expires_on_root_deletion() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        for path in ["/", "/sub"] {
            cache.store_directory(path, &Default::default())?;
        }
        let (_tx, rx) = mpsc::channel();
        let other = collect(
            |_| Ok(page("elsewhere", Some("drive-root"), false)),
            Some("start".into()),
            &rx,
        )?;
        assert!(cache.apply_delta("mounted-folder", other)?.is_empty());
        assert!(cache.directory("/", Duration::from_secs(3600))?.is_some());
        let deleted = collect(
            |_| Ok(page("mounted-folder", None, false)),
            cache.cursor()?,
            &rx,
        )?;
        assert_eq!(cache.apply_delta("mounted-folder", deleted)?.len(), 2);
        assert!(
            cache
                .directory("/sub", Duration::from_secs(3600))?
                .is_none()
        );
        assert!(cache.directory("/sub", Duration::MAX)?.is_some());
        Ok(())
    }

    #[test]
    fn drive_cursor_covers_directly_mounted_folders_and_unmounted_siblings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        for path in ["/", "/A/B", "/A/B/sub", "/Other"] {
            cache.store_directory(path, &Default::default())?;
        }
        cache.db.lock().execute_batch(
            "INSERT INTO folder_roots VALUES('/A','a'),('/A/B','b'),('/Other','other')",
        )?;
        let (_tx, rx) = mpsc::channel();
        let changed = collect(
            |_| Ok(page("new", Some("b"), false)),
            Some("cursor".into()),
            &rx,
        )?;
        assert_eq!(
            cache.apply_delta("root", changed)?,
            HashSet::from(["/A/B".into()])
        );
        let other = collect(
            |_| Ok(page("new2", Some("other"), false)),
            cache.cursor()?,
            &rx,
        )?;
        assert_eq!(
            cache.apply_delta("root", other)?,
            HashSet::from(["/Other".into()])
        );
        let deleted = collect(|_| Ok(page("a", None, false)), cache.cursor()?, &rx)?;
        let dirty = cache.apply_delta("root", deleted)?;
        assert!(dirty.contains("/A/B/sub") && dirty.contains("/") && !dirty.contains("/Other"));
        Ok(())
    }

    #[test]
    fn interrupted_pages_and_expired_cursors() -> Result<()> {
        let (_tx, rx) = mpsc::channel();
        assert!(collect(|_| Ok(page("a", None, true)), Some("old".into()), &rx).is_err());
        let reset = collect(
            |link| {
                if link.is_some() {
                    Err(error(libc::ESTALE))
                } else {
                    Ok(page("a", None, false))
                }
            },
            Some("old".into()),
            &rx,
        )?;
        assert!(reset.reset);
        drop(_tx);
        assert!(collect(|_| panic!(), None, &rx).is_err());
        Ok(())
    }
}
