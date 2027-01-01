//! Standalone mtime updates carry the version seen at setattr. They never
//! require a content download. Mounted callers serialize on the file's live
//! lock; unmounted sync owns the cache exclusively.
use super::*;
use crate::logging::foreground::measure;
use std::sync::mpsc;

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Timestamp {
    pub version: Version,
    #[serde(with = "crate::drive::timestamp")]
    pub modified: SystemTime,
}

pub(super) struct ActiveTime {
    latest: Timestamp,
    // Retain the server's confirmation across local publication failures.
    reply: Option<Item>,
}

fn check_rfc3339_range(modified: SystemTime) -> Result<()> {
    // Check before converting an extreme SystemTime to OffsetDateTime.
    // Round down so even a fraction before year zero is rejected.
    let seconds = match modified.duration_since(UNIX_EPOCH) {
        Ok(age) => i128::from(age.as_secs()),
        Err(err) => {
            -i128::from(err.duration().as_secs()) - i128::from(err.duration().subsec_nanos() != 0)
        }
    };
    ensure!(
        (-62_167_219_200..253_402_300_800).contains(&seconds),
        error(libc::EINVAL)
    );
    Ok(())
}

pub(super) struct TimeWrite {
    path: String,
    bytes: Vec<u8>,
    replace: bool,
    reply: mpsc::Sender<Result<()>>,
}

impl TimeWrite {
    fn apply(&self, db: &Connection) -> Result<()> {
        if self.replace {
            let changed = db
                .prepare_cached("UPDATE pending_times SET job=? WHERE path=? AND state='queued'")?
                .execute(params![self.bytes, self.path])?;
            ensure!(changed == 1, error(libc::EBUSY));
        } else {
            Cache::check_edits(db, &self.path)?;
            Cache::check_deletes(db, &self.path)?;
            db.prepare_cached("INSERT INTO pending_times(path,job,state) VALUES(?,?,'queued')")?
                .execute(params![self.path, self.bytes])?;
        }
        Ok(())
    }
}

pub(super) fn pending(db: &Connection) -> Result<Vec<(String, String)>> {
    if !db.table_exists(None, "pending_times")? {
        return Ok(vec![]);
    }
    Ok(db
        .prepare("SELECT path,state FROM pending_times ORDER BY path")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

impl Cache {
    pub fn pending_times(&self) -> Result<Vec<(String, String)>> {
        pending(&self.lookup.lock())
    }

    // Mounted callers hold the inode live lock while opening, updating or
    // closing this window. Maintenance must never flush a follow-up with
    // the old validator, so keep these separate from buffered_times.
    pub(crate) fn begin_time_request(&self, path: &str, job: &Timestamp) -> Option<Item> {
        self.active_times
            .lock()
            .entry(path.to_owned())
            .or_insert_with(|| ActiveTime {
                latest: job.clone(),
                reply: None,
            })
            .reply
            .clone()
    }

    pub(crate) fn retain_time_reply(&self, path: &str, item: &Item) {
        self.active_times
            .lock()
            .get_mut(path)
            .expect("active timestamp request")
            .reply = Some(item.clone());
    }

    pub(crate) fn time_in_flight(&self, path: &str) -> bool {
        self.active_times.lock().contains_key(path)
    }

    pub(crate) fn time_in_flight_for(&self, path: &str, version: &Version) -> bool {
        self.active_times
            .lock()
            .get(path)
            .is_some_and(|active| active.latest.version == *version)
    }

    pub(crate) fn end_time_request(&self, path: &str) -> Timestamp {
        self.active_times
            .lock()
            .remove(path)
            .expect("active timestamp request")
            .latest
    }

    pub(crate) fn timestamp(&self, path: &str) -> Result<Option<Timestamp>> {
        if let Some(job) = self.active_times.lock().get(path).map(|a| a.latest.clone()) {
            return Ok(Some(job));
        }
        if let Some(job) = self.buffered_times.lock().get(path).cloned() {
            return Ok(Some(job));
        }
        self.read_time(path, false)
    }

    pub(crate) fn queued_time(&self, path: &str) -> Result<Option<Timestamp>> {
        if !self.time_in_flight(path) {
            self.flush_time_for(path)?;
        }
        self.read_time(path, true)
    }

    fn read_time(&self, path: &str, queued: bool) -> Result<Option<Timestamp>> {
        let db = self.lookup.lock();
        Ok(db
            .prepare_cached(
                "SELECT job FROM pending_times WHERE path=? AND (NOT ? OR state='queued')",
            )?
            .query_row(params![path, queued], |r| r.get::<_, Vec<u8>>(0))
            .optional()?
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()?)
    }

    // The inode writer serializes same-path operations. Only standalone
    // metadata can be lost before the next maintenance tick. Never stage
    // file contents, move intents or an upload result in this buffer.
    pub(crate) fn buffer_time(
        &self,
        path: &str,
        version: &Version,
        modified: SystemTime,
    ) -> Result<()> {
        const LIMIT: usize = 256;
        check_rfc3339_range(modified)?;
        if let Some(active) = self.active_times.lock().get_mut(path) {
            ensure!(active.latest.version == *version, error(libc::ESTALE));
            active.latest.modified = modified;
            return Ok(());
        }
        let mut times = self.buffered_times.lock();
        if let Some(job) = times.get_mut(path) {
            ensure!(job.version == *version, error(libc::ESTALE));
            job.modified = modified;
            return Ok(());
        }
        drop(times);
        if let Some(previous) = self.read_time(path, true)? {
            ensure!(previous.version == *version, error(libc::ESTALE));
            if previous.modified == modified {
                return Ok(());
            }
        } else {
            let db = self.lookup.lock();
            Self::check_edits(&db, path)?;
            Self::check_deletes(&db, path)?;
        }
        let mut times = self.buffered_times.lock();
        while times.len() >= LIMIT {
            drop(times);
            self.flush_buffered_times()?;
            times = self.buffered_times.lock();
        }
        times.insert(
            path.to_owned(),
            Timestamp {
                version: version.clone(),
                modified,
            },
        );
        Ok(())
    }

    pub(super) fn flush_time_for(&self, path: &str) -> Result<()> {
        // A content edit cannot supersede an unpublished validator.
        ensure!(!self.time_in_flight(path), error(libc::EBUSY));
        if self.buffered_times.lock().contains_key(path) {
            self.flush_buffered_times()?;
        }
        Ok(())
    }

    pub(crate) fn flush_buffered_times(&self) -> Result<()> {
        if self.buffered_times.lock().is_empty() {
            return Ok(());
        }
        // Always acquire the writer first. Keep the overlay visible until
        // commit succeeds, including on disk-full and transaction failures.
        let mut db = self.db.lock();
        // Let readers and new touches proceed while SQLite syncs the WAL.
        let times = self.buffered_times.lock().clone();
        if times.is_empty() {
            return Ok(());
        }
        let tx = db.transaction()?;
        {
            // Separate statements preserve the history trigger's conflict
            // policy when the same path changes twice before history flushes.
            let mut update = tx
                .prepare_cached("UPDATE pending_times SET job=? WHERE path=? AND state='queued'")?;
            let mut insert = tx
                .prepare_cached("INSERT INTO pending_times(path,job,state) VALUES(?,?,'queued')")?;
            for (path, job) in &times {
                let bytes = serde_json::to_vec(job)?;
                if update.execute(params![bytes, path])? == 0 {
                    insert.execute(params![path, bytes])?;
                }
            }
        }
        measure("timestamp_commit", || tx.commit())?;
        let count = times.len();
        // A timestamp that arrived during commit belongs to the next batch.
        self.buffered_times
            .lock()
            .retain(|path, job| times.get(path) != Some(job));
        drop(db);
        event!("timestamp batch committed files={count}");
        Ok(())
    }

    pub(crate) fn queue_time(
        &self,
        path: &str,
        version: &Version,
        modified: SystemTime,
    ) -> Result<()> {
        check_rfc3339_range(modified)?;
        let previous = self.queued_time(path)?;
        if let Some(previous) = &previous {
            ensure!(previous.version == *version, error(libc::ESTALE));
            if previous.modified == modified {
                return Ok(());
            }
        }
        let (reply, result) = mpsc::channel();
        let write = TimeWrite {
            path: path.to_owned(),
            bytes: serde_json::to_vec(&Timestamp {
                version: version.clone(),
                modified,
            })?,
            replace: previous.is_some(),
            reply,
        };
        // The first caller waits for the writer. Others join until it takes
        // the batch. Never wait for more work or hold the queue across I/O.
        let first = {
            let mut writes = self.time_writes.lock();
            writes.push(write);
            writes.len() == 1
        };
        if first {
            self.commit_times()?;
        }
        measure("timestamp_batch", || result.recv()).context("Timestamp batch did not commit")?
    }

    fn commit_times(&self) -> Result<()> {
        let mut db = self.db.lock();
        let writes = std::mem::take(&mut *self.time_writes.lock());
        let tx = db.transaction()?;
        let mut replies = Vec::with_capacity(writes.len());
        for write in writes {
            let result = write.apply(&tx);
            // A busy path rejects just that request. A database error can
            // roll back the entire transaction, so never continue in autocommit.
            if let Err(err) = &result
                && err
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    != Some(libc::EBUSY)
            {
                return result;
            }
            replies.push((write.reply, result));
        }
        measure("timestamp_commit", || tx.commit())?;
        drop(db);
        for (reply, result) in replies {
            let _ = reply.send(result);
        }
        Ok(())
    }

    // A later content write sets its own mtime. Supersede only an unsent
    // update for the exact same version, as part of entering editing state.
    pub(super) fn supersede_time(
        db: &Connection,
        path: &str,
        version: Option<&Version>,
    ) -> Result<()> {
        if let Some((bytes, state)) = db
            .prepare_cached("SELECT job,state FROM pending_times WHERE path=?")?
            .query_row([path], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        {
            let job: Timestamp = serde_json::from_slice(&bytes)?;
            ensure!(
                state == "queued" && version == Some(&job.version),
                error(libc::EBUSY)
            );
            db.execute("DELETE FROM pending_times WHERE path=?", [path])?;
        }
        Ok(())
    }

    pub(crate) fn send_time(&self, drive: &dyn Drive, path: &str, job: &Timestamp) -> Result<Item> {
        let relative = self.relative(path)?;
        drive.set_modified(relative, &job.version, job.modified)
    }

    pub(crate) fn time_failed(
        &self,
        path: &str,
        latest: &Timestamp,
        err: &anyhow::Error,
    ) -> Result<()> {
        let conflict = err.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.raw_os_error(),
                Some(libc::ESTALE | libc::ENOENT | libc::ENOTDIR)
            )
        });
        let state = if conflict { "conflict" } else { "pending" };
        self.db.lock().execute(
            "UPDATE pending_times SET state=?,job=? WHERE path=?",
            params![state, serde_json::to_vec(latest)?, path],
        )?;
        Ok(())
    }

    pub fn sync_time(&self, drive: &dyn Drive, path: &str) -> Result<()> {
        let job = self.timestamp(path)?.context("Missing timestamp update")?;
        let saved = self.send_time(drive, path, &job).inspect_err(|err| {
            let _ = self.time_failed(path, &job, err);
        })?;
        self.commit_modified(path, &job.version, &saved, None)
    }

    pub fn cancel_time(&self, path: &str) -> Result<()> {
        let db = self.db.lock();
        let absolute = scope::absolute(&scope::selected(&db)?, path)?;
        ensure!(
            db.execute("DELETE FROM pending_times WHERE path=?", [absolute])? == 1,
            "No pending timestamp for this path"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::Local;
    use std::time::Duration;

    #[test]
    fn invalid_touches_cannot_poison_a_batch_or_replace_an_accepted_time() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let file = drive.0.join("valid");
        fs::write(&file, b"contents")?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&drive)?;
        let version = Local::item(&file)?.version.unwrap();
        let invalid = UNIX_EPOCH + Duration::from_secs(253_402_300_800);
        let valid = UNIX_EPOCH + Duration::from_secs(12345);
        assert!(cache.buffer_time("/invalid", &version, invalid).is_err());
        cache.buffer_time("/valid", &version, valid)?;
        assert!(cache.buffer_time("/valid", &version, invalid).is_err());
        cache.flush_buffered_times()?;
        let job = cache.queued_time("/valid")?.unwrap();
        cache.begin_time_request("/valid", &job);
        assert!(cache.buffer_time("/valid", &version, invalid).is_err());
        assert_eq!(cache.end_time_request("/valid").modified, valid);
        cache.sync_time(&drive, "/valid")?;
        assert_eq!(fs::metadata(file)?.modified()?, valid);
        assert!(cache.pending_times()?.is_empty());
        Ok(())
    }

    #[test]
    fn offline_timestamp_rejects_out_of_range_values_before_journaling() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        let version = Version {
            id: "item".into(),
            etag: "first".into(),
        };
        let stamp = UNIX_EPOCH + Duration::from_secs(12345);
        cache.queue_time("/note", &version, stamp)?;
        for invalid in [
            UNIX_EPOCH + Duration::from_secs(31_600_000_000_000),
            UNIX_EPOCH + Duration::from_secs(253_402_300_800),
            UNIX_EPOCH - Duration::new(62_167_219_200, 1),
        ] {
            let err = cache.queue_time("/note", &version, invalid).unwrap_err();
            assert_eq!(
                err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
                Some(libc::EINVAL)
            );
        }
        assert_eq!(cache.queued_time("/note")?.unwrap().modified, stamp);
        Ok(())
    }

    #[test]
    fn buffered_touches_coalesce_and_survive_failed_or_overlapping_flushes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Arc::new(Cache::open(&tmp.path().join("state"), 0)?);
        let version = Version {
            id: "item".into(),
            etag: "first".into(),
        };
        let stamp = UNIX_EPOCH + Duration::from_secs(42);
        for i in 0..=42 {
            cache.buffer_time(
                "/folder/note",
                &version,
                UNIX_EPOCH + Duration::from_secs(i),
            )?;
        }
        assert_eq!(cache.timestamp("/folder/note")?.unwrap().modified, stamp);
        assert!(cache.pending_times()?.is_empty());
        assert!(cache.require_clean("/folder").is_err());
        let other = Version {
            etag: "changed".into(),
            ..version.clone()
        };
        assert!(
            cache
                .buffer_time("/folder/note", &other, UNIX_EPOCH)
                .is_err()
        );
        cache.db.lock().commit_hook(Some(|| true))?;
        assert!(cache.flush_buffered_times().is_err());
        assert_eq!(cache.timestamp("/folder/note")?.unwrap().modified, stamp);
        let weak = Arc::downgrade(&cache);
        let next = stamp + Duration::from_secs(1);
        cache.db.lock().commit_hook(Some(move || {
            weak.upgrade()
                .unwrap()
                .buffer_time("/folder/note", &version, next)
                .unwrap();
            false
        }))?;
        cache.flush_buffered_times()?;
        cache.db.lock().commit_hook(None::<fn() -> bool>)?;
        assert_eq!(
            cache.read_time("/folder/note", true)?.unwrap().modified,
            stamp
        );
        assert_eq!(cache.timestamp("/folder/note")?.unwrap().modified, next);
        assert_eq!(cache.queued_time("/folder/note")?.unwrap().modified, next);
        assert_eq!(cache.pending_times()?.len(), 1);
        assert!(cache.buffered_times.lock().is_empty());
        Ok(())
    }

    #[test]
    fn overlapping_timestamps_share_one_commit_and_report_failures() -> Result<()> {
        for veto in [false, true] {
            let tmp = tempfile::tempdir()?;
            let cache = Cache::open(&tmp.path().join("state"), 0)?;
            let version = Version {
                id: "original".into(),
                etag: "v1".into(),
            };
            let stamp = UNIX_EPOCH + Duration::from_secs(123);
            cache.queue_time("/replace", &version, UNIX_EPOCH)?;
            cache.queue_time("/busy/child", &version, UNIX_EPOCH)?;
            let count = Arc::new(AtomicU64::new(0));
            let commits = count.clone();
            let mut db = cache.db.lock();
            db.commit_hook(Some(move || {
                commits.fetch_add(1, Relaxed);
                veto
            }))?;
            let paths = ["/new", "/replace", "/busy", "/other"];
            std::thread::scope(|scope| -> Result<()> {
                let requests: Vec<_> = paths
                    .iter()
                    .map(|path| scope.spawn(|| cache.queue_time(path, &version, stamp)))
                    .collect();
                // Block the writer until all four requests are in one batch.
                let start = std::time::Instant::now();
                while cache.time_writes.lock().len() != paths.len() {
                    if start.elapsed() > Duration::from_secs(3) {
                        drop(db);
                        bail!("timestamp requests did not join the batch");
                    }
                    std::thread::yield_now();
                }
                assert!(requests.iter().all(|r| !r.is_finished()));
                drop(db);
                for (path, request) in paths.iter().zip(requests) {
                    let result = request.join().unwrap();
                    if veto {
                        assert!(result.is_err());
                    } else if *path == "/busy" {
                        assert_eq!(
                            result.unwrap_err().downcast::<io::Error>()?.raw_os_error(),
                            Some(libc::EBUSY)
                        );
                    } else {
                        result?;
                    }
                }
                Ok(())
            })?;
            assert_eq!(count.load(Relaxed), 1);
            assert!(cache.timestamp("/busy")?.is_none());
            assert_eq!(
                cache.timestamp("/replace")?.unwrap().modified,
                if veto { UNIX_EPOCH } else { stamp }
            );
            for path in ["/new", "/other"] {
                assert_eq!(
                    cache.timestamp(path)?.map(|job| job.modified),
                    (!veto).then_some(stamp)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn timestamp_restart_coalesces_and_rejects_replacements() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let file = drive.0.join("note");
        fs::write(&file, b"original")?;
        let open = || -> Result<Cache> {
            let cache = Cache::open(&root, 0)?;
            cache.bind(&drive)?;
            Ok(cache)
        };
        let cache = open()?;
        let version = Local::item(&file)?.version.unwrap();
        let stamp = UNIX_EPOCH + Duration::from_secs(1_600_000_001);
        cache.queue_time("/note", &version, UNIX_EPOCH)?;
        cache.queue_time("/note", &version, stamp)?;
        assert_eq!(cache.pending_times()?.len(), 1);
        assert_eq!(Local::item(&file)?.version, Some(version));
        drop(cache);
        let cache = open()?;
        assert_eq!(cache.timestamp("/note")?.unwrap().modified, stamp);
        cache.sync_time(&drive, "/note")?;
        assert_eq!(file.metadata()?.modified()?, stamp);
        assert!(cache.pending_times()?.is_empty());
        let current = Local::item(&file)?.version.unwrap();
        cache.queue_time("/note", &current, UNIX_EPOCH)?;
        fs::rename(&file, drive.0.join("old"))?;
        fs::write(&file, b"other device")?;
        let replacement = Local::item(&file)?;
        assert!(cache.sync_time(&drive, "/note").is_err());
        assert_eq!(Local::item(&file)?, replacement);
        assert_eq!(Cache::live_report(&root)?.times[0].1, "conflict");
        cache.cancel_time("/note")?;
        assert!(cache.pending_times()?.is_empty());
        Ok(())
    }
}
