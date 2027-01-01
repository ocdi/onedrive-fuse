use super::*;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Pool {
    last: Option<Instant>,
    ready: Vec<NamedTempFile>,
}

pub(super) struct Save {
    path: String,
    reply: mpsc::Sender<bool>,
}

impl Cache {
    // During a burst, create the empty inodes together so their metadata
    // can share a filesystem log flush. Each is used once. Unclaimed names
    // follow the same startup cleanup as interrupted staged revisions.
    pub(crate) fn stage_creation(&self) -> Result<NamedTempFile> {
        let mut pool = self.creations.lock();
        let now = Instant::now();
        let burst = pool
            .last
            .replace(now)
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1));
        if let Some(tmp) = pool.ready.pop() {
            drop(pool);
            tmp.as_file().set_modified(SystemTime::now())?;
            return Ok(tmp);
        }
        let create = || {
            tempfile::Builder::new()
                .prefix(REVISION_PREFIX)
                .tempfile_in(&self.blobs)
        };
        let tmp = create()?;
        let dir = File::open(&self.blobs)?;
        let mut extra = Vec::new();
        if burst {
            for _ in 1..8 {
                let Ok(spare) = create() else { break };
                extra.push(spare);
            }
        }
        tmp.as_file().sync_all()?;
        for spare in &extra {
            spare.as_file().sync_all()?;
        }
        dir.sync_all()?;
        pool.ready = extra;
        Ok(tmp)
    }

    // Each caller has synced its own data and holds its inode writer.
    // Share a FULL commit only with saves already waiting for SQLite.
    pub(super) fn queue_edit(&self, path: &str) -> Result<()> {
        let (reply, result) = mpsc::channel();
        let first = {
            let mut saves = self.saves.lock();
            saves.push(Save {
                path: path.into(),
                reply,
            });
            saves.len() == 1
        };
        if first {
            let mut db = self.db.lock();
            let saves = std::mem::take(&mut *self.saves.lock());
            let tx = db.transaction()?;
            let mut replies = Vec::with_capacity(saves.len());
            for save in saves {
                let changed = tx.execute(
                    "UPDATE files SET state='queued' WHERE path=? AND state='editing'",
                    [save.path],
                )?;
                replies.push((save.reply, changed == 1));
            }
            measure("queue_commit", || tx.commit())?;
            drop(db);
            for (reply, changed) in replies {
                let _ = reply.send(changed);
            }
        }
        ensure!(
            measure("queue_wait", || result.recv()).context("Save batch did not commit")?,
            "Missing edit to queue"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_files_are_distinct_and_only_saved_bytes_survive_restart() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        {
            let cache = Cache::open(&state, 0)?;
            cache.creations.lock().last = Some(Instant::now());
            let first = cache.stage_creation()?;
            let first_path = first.path().to_owned();
            first.as_file().write_all_at(b"private", 0)?;
            cache
                .creations
                .lock()
                .ready
                .last()
                .unwrap()
                .as_file()
                .set_modified(UNIX_EPOCH)?;
            let second = cache.stage_creation()?;
            assert_ne!(first_path, second.path());
            assert_eq!(second.as_file().metadata()?.len(), 0);
            assert!(second.as_file().metadata()?.modified()? > UNIX_EPOCH);
            let file = cache.install_checked("/saved", None, false, second, None)?;
            file.write_all_at(b"saved", 0)?;
            cache.enqueue("/saved", &file, None)?;
            // Simulate a spare left by an interrupted process.
            cache.creations.lock().ready.pop().unwrap().keep()?;
        }
        let cache = Cache::open(&state, 0)?;
        let entry = cache.queued("/saved")?.unwrap();
        assert_eq!(fs::read(cache.blobs.join(entry.blob))?, b"saved");
        assert_eq!(cache.blobs.read_dir()?.count(), 1);
        Ok(())
    }

    #[test]
    fn concurrent_flushes_share_one_commit_and_wait_for_its_result() -> Result<()> {
        for veto in [false, true] {
            let tmp = tempfile::tempdir()?;
            let cache = Cache::open(&tmp.path().join("state"), 0)?;
            let paths = ["/one", "/two"];
            let mut files = Vec::new();
            for path in paths {
                let file =
                    cache.install_checked(path, None, false, cache.stage_creation()?, None)?;
                file.write_all_at(path.as_bytes(), 0)?;
                files.push(file);
            }
            let count = Arc::new(AtomicU64::new(0));
            let commits = count.clone();
            let mut db = cache.db.lock();
            db.commit_hook(Some(move || {
                commits.fetch_add(1, Relaxed);
                veto
            }))?;
            std::thread::scope(|scope| -> Result<()> {
                let cache = &cache;
                let requests: Vec<_> = paths
                    .into_iter()
                    .zip(&files)
                    .map(|(path, file)| scope.spawn(move || cache.enqueue(path, file, None)))
                    .collect();
                let start = Instant::now();
                while cache.saves.lock().len() != requests.len() {
                    if start.elapsed() > Duration::from_secs(5) {
                        drop(db);
                        bail!("flushes did not join");
                    }
                    std::thread::yield_now();
                }
                let waiting = requests.iter().all(|r| !r.is_finished());
                drop(db);
                assert!(waiting);
                for request in requests {
                    assert_eq!(request.join().unwrap().is_err(), veto);
                }
                Ok(())
            })?;
            assert_eq!(count.load(Relaxed), 1);
            for path in paths {
                assert_eq!(cache.queued(path)?.is_some(), !veto);
            }
        }
        Ok(())
    }
}
