//! Display metadata only. Recovery and retries never consult these tables.
use super::*;

// Remove persistent timestamp triggers from earlier development builds
// before recovery touches any journal rows.
pub(super) fn detach(db: &Connection) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    for table in [
        "files",
        "pending_moves",
        "pending_dirs",
        "pending_deletes",
        "pins",
    ] {
        for action in ["insert", "change", "delete"] {
            tx.execute_batch(&format!("DROP TRIGGER IF EXISTS time_{table}_{action}"))?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn init(db: &Connection) -> Result<()> {
    db.pragma_update(None, "temp_store", "MEMORY")?;
    let db = db.unchecked_transaction()?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_history (
            id INTEGER PRIMARY KEY, operation TEXT NOT NULL, path TEXT NOT NULL,
            source TEXT, at INTEGER NOT NULL DEFAULT (unixepoch())
         );
         DELETE FROM sync_history WHERE at < unixepoch()-86400;
         DELETE FROM sync_history WHERE operation='upload' AND id NOT IN
            (SELECT max(id) FROM sync_history WHERE operation='upload' GROUP BY path);
         -- Replace before trimming so a repeat save cannot evict another file.
         CREATE TRIGGER IF NOT EXISTS replace_upload_history BEFORE INSERT ON sync_history
         WHEN new.operation='upload' BEGIN
            DELETE FROM sync_history WHERE operation='upload' AND path=new.path;
         END;
         CREATE TRIGGER IF NOT EXISTS trim_sync_history AFTER INSERT ON sync_history
         BEGIN
            DELETE FROM sync_history WHERE at < unixepoch()-86400 OR id <=
                (SELECT id FROM sync_history ORDER BY id DESC LIMIT 1 OFFSET 100);
         END;
         CREATE TABLE IF NOT EXISTS sync_times (
            journal TEXT NOT NULL, path TEXT NOT NULL, at INTEGER NOT NULL,
            PRIMARY KEY(journal,path)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS sync_delete_sizes (
            path TEXT PRIMARY KEY, id TEXT NOT NULL, etag TEXT NOT NULL, size INTEGER NOT NULL
         ) WITHOUT ROWID;
         DELETE FROM sync_delete_sizes WHERE NOT EXISTS
           (SELECT 1 FROM pending_deletes d WHERE d.path=sync_delete_sizes.path
            AND d.id=sync_delete_sizes.id AND d.etag=sync_delete_sizes.etag);
         CREATE TEMP TABLE time_changes (
            journal TEXT NOT NULL, path TEXT NOT NULL, at INTEGER,
            PRIMARY KEY(journal,path)
         ) WITHOUT ROWID;",
    )?;
    for (column, kind) in [
        ("size", "INTEGER"),
        ("revision", "BLOB"),
        ("retrieved", "INTEGER"),
        ("read_bytes", "INTEGER"),
    ] {
        if !db.column_exists(None, "sync_history", column)? {
            db.execute_batch(&format!(
                "ALTER TABLE sync_history ADD COLUMN {column} {kind}"
            ))?;
        }
    }
    // Keep old journal layouts readable by older clients. Timestamp the
    // current state, never a cache hit, and leave pre-upgrade times unknown.
    for (table, columns, changed, pending) in [
        (
            "files",
            "state,path,blob",
            "old.state!=new.state OR old.blob!=new.blob",
            "new.state!='clean'",
        ),
        (
            "pending_times",
            "state,path,job",
            "old.state!=new.state OR old.job!=new.job",
            "1",
        ),
        ("pending_moves", "state,path", "old.state!=new.state", "1"),
        ("pending_dirs", "state,path", "old.state!=new.state", "1"),
        ("pending_deletes", "state,path", "old.state!=new.state", "1"),
        (
            "pins",
            "complete,path",
            "old.complete!=new.complete",
            "new.complete!=1",
        ),
    ] {
        let was_pending = pending.replace("new.", "old.");
        db.execute_batch(&format!(
            "DELETE FROM sync_times WHERE journal='{table}' AND NOT EXISTS
                (SELECT 1 FROM {table} AS new WHERE new.path=sync_times.path AND {pending});
             CREATE TEMP TRIGGER time_{table}_insert AFTER INSERT ON main.{table}
             WHEN {pending} BEGIN
                INSERT INTO time_changes VALUES('{table}',new.path,unixepoch())
                    ON CONFLICT(journal,path) DO UPDATE SET at=excluded.at;
             END;
             CREATE TEMP TRIGGER time_{table}_change AFTER UPDATE OF {columns} ON main.{table}
             WHEN ({pending} OR {was_pending}) AND (old.path!=new.path OR {changed}) BEGIN
                INSERT OR REPLACE INTO time_changes VALUES('{table}',old.path,NULL);
                INSERT OR REPLACE INTO time_changes SELECT '{table}',new.path,unixepoch() WHERE {pending};
             END;
             CREATE TEMP TRIGGER time_{table}_delete AFTER DELETE ON main.{table}
             WHEN {was_pending} BEGIN
                INSERT OR REPLACE INTO time_changes VALUES('{table}',old.path,NULL);
             END;"
        ))?;
    }
    db.commit()?;
    Ok(())
}

pub(crate) type DownloadSender = std::sync::mpsc::SyncSender<DownloadEvent>;

#[derive(Clone)]
pub(crate) struct DownloadEvent {
    pub(crate) path: String,
    pub(crate) full: bool,
    pub(super) retrieved: u64,
    pub(super) read: u64,
    size: u64,
    revision: Option<[u8; 32]>,
    pub(super) at: i64,
}

impl DownloadEvent {
    pub(super) fn new(path: &str, item: &Item, read: u64, retrieved: u64) -> Self {
        use sha2::{Digest, Sha256};
        // Match a later read without keeping the raw remote identifiers.
        let revision = item.version.as_ref().map(|v| {
            Sha256::new()
                .chain_update((v.id.len() as u64).to_le_bytes())
                .chain_update(&v.id)
                .chain_update(&v.etag)
                .finalize()
                .into()
        });
        Self {
            path: path.into(),
            full: read == item.size,
            read,
            retrieved,
            size: item.size,
            revision,
            at: now() / 1_000_000_000,
        }
    }

    pub(crate) fn record(&self, cache: &Cache, _writer: &parking_lot::MutexGuard<'_, Connection>) {
        if self.save(&cache.bookkeeping.lock()).is_err() {
            event!("sync history unavailable");
        }
    }

    fn save(&self, db: &Connection) -> Result<()> {
        let tx = db.unchecked_transaction()?;
        let size = i64::try_from(self.size)?;
        let key = params![self.path, self.revision, size];
        // A delayed preview must not downgrade a full read. A cache hit
        // can finish a preview, but normally needs no write transaction.
        let exists = |operation: &str| -> Result<bool> {
            Ok(tx
                .prepare_cached(
                    "SELECT 1 FROM sync_history WHERE path=? AND revision IS ? AND size=?
                 AND operation=? AND at>=unixepoch()-86400",
                )?
                .exists(params![self.path, self.revision, size, operation])?)
        };
        if (!self.full && exists("download")?) || (self.retrieved == 0 && !exists("partial")?) {
            return Ok(());
        }
        // Reinsert atomically so promotion also refreshes the retention order.
        tx.execute(
            "DELETE FROM sync_history WHERE path=? AND revision IS ? AND size=?
             AND operation='partial' AND at>=unixepoch()-86400",
            key,
        )?;
        tx.execute(
            "INSERT INTO sync_history(operation,path,size,revision,at,retrieved,read_bytes) VALUES(?,?,?,?,?,?,?)",
            params![
                if self.full { "download" } else { "partial" },
                self.path,
                size,
                self.revision,
                self.at,
                i64::try_from(self.retrieved)?,
                i64::try_from(self.read)?
            ],
        )?;
        tx.commit()?;
        Ok(())
    }
}

impl Cache {
    // Stage changes transactionally in memory so rolled-back edits leave no
    // timestamps. Persist them separately from recovery and remote commits.
    pub(crate) fn flush_times(&self) -> Result<()> {
        let Some(db) = self.db.try_lock() else {
            return Ok(());
        };
        if !db
            .prepare_cached("SELECT 1 FROM temp.time_changes LIMIT 1")?
            .exists([])?
        {
            return Ok(());
        }
        let result = db.unchecked_transaction().and_then(|tx| {
            tx.execute_batch(
                "DELETE FROM sync_times WHERE (journal,path) IN
                (SELECT journal,path FROM temp.time_changes WHERE at IS NULL);
             DELETE FROM sync_delete_sizes WHERE path IN
                (SELECT path FROM temp.time_changes WHERE journal='pending_deletes' AND at IS NULL);
             INSERT OR REPLACE INTO sync_times SELECT * FROM temp.time_changes WHERE at IS NOT NULL;
             DELETE FROM temp.time_changes;",
            )?;
            tx.commit()
        });
        if result.is_err() {
            // Persistent disk failures must not grow the in-memory backlog.
            let _ = db.execute("DELETE FROM temp.time_changes", []);
        }
        result?;
        Ok(())
    }

    /// Record only confirmed operations. A history failure must never roll
    /// back the journal or cause a successful remote change to be replayed.
    pub(crate) fn completed(
        &self,
        db: &parking_lot::MutexGuard<'_, Connection>,
        operation: &str,
        path: &str,
        source: Option<&str>,
    ) {
        self.completed_size(db, operation, path, source, None)
    }

    // Serialize history with the journal, but avoid a second disk flush
    // for display data after the actual operation is durable.
    pub(crate) fn completed_size(
        &self,
        _writer: &parking_lot::MutexGuard<'_, Connection>,
        operation: &str,
        path: &str,
        source: Option<&str>,
        size: Option<u64>,
    ) {
        if self
            .bookkeeping
            .lock()
            .execute(
                "INSERT INTO sync_history(operation,path,source,size) VALUES(?,?,?,?)",
                params![
                    operation,
                    path,
                    source,
                    size.and_then(|s| i64::try_from(s).ok())
                ],
            )
            .is_err()
        {
            event!("sync history unavailable");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::Local;

    impl DownloadCoverage {
        fn take_download(&mut self, size: u64) -> bool {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let item = Item {
                size,
                version: None,
                folder: false,
                content: None,
                has_thumbnail: None,
                shared: false,
                modified: UNIX_EPOCH,
            };
            self.report("/test", &item, &tx);
            rx.try_recv()
                .is_ok_and(|event| event.full && event.retrieved > 0)
        }
    }

    #[test]
    fn overlapping_read_ahead_completes_only_when_the_gap_is_filled() -> Result<()> {
        let item = Item {
            size: 100,
            version: None,
            content: None,
            has_thumbnail: None,
            shared: false,
            folder: false,
            modified: UNIX_EPOCH,
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        let mut coverage = DownloadCoverage::default();
        coverage.retrieved(60, 40);
        coverage.retrieved(0, 50);
        coverage.retrieved(20, 30);
        coverage.delivered(0, 1);
        coverage.report("/file", &item, &tx);
        let partial = rx.try_recv()?;
        assert_eq!(partial.retrieved, 120);
        assert!(!partial.full);
        coverage.retrieved(50, 10);
        coverage.delivered(50, 1);
        coverage.report("/file", &item, &tx);
        let complete = rx.try_recv()?;
        assert!(complete.full);
        assert_eq!((complete.read, complete.retrieved), (2, 130));
        coverage.delivered(0, 100);
        coverage.report("/file", &item, &tx);
        coverage.finish(&tx);
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn close_reports_distinct_reads_and_retries_a_blocked_completion() -> Result<()> {
        let item = Item {
            size: 100,
            version: None,
            content: None,
            has_thumbnail: None,
            shared: false,
            folder: false,
            modified: UNIX_EPOCH,
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let mut coverage = DownloadCoverage::default();
        coverage.retrieved(0, 80);
        coverage.delivered(10, 20);
        coverage.report("/file", &item, &tx);
        coverage.delivered(20, 30);
        coverage.retrieved(10, 50);
        assert_eq!(rx.try_recv()?.read, 20);
        coverage.finish(&tx);
        let partial = rx.try_recv()?;
        assert_eq!((partial.read, partial.retrieved), (40, 130));
        coverage.report("/file", &item, &tx);
        coverage.delivered(0, 100);
        coverage.report("/file", &item, &tx);
        assert!(!rx.try_recv()?.full);
        coverage.finish(&tx);
        assert!(rx.try_recv()?.full);
        Ok(())
    }

    #[test]
    fn old_history_keeps_its_entries_when_sizes_are_added() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        cache.db.lock().execute_batch(
            "DROP TABLE sync_history;
             CREATE TABLE sync_history(id INTEGER PRIMARY KEY,operation TEXT,path TEXT,source TEXT,at INTEGER DEFAULT (unixepoch()));
             INSERT INTO sync_history(operation,path) VALUES('download','/old');"
        )?;
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        assert!(cache.db.lock().prepare(
            "SELECT 1 FROM sync_history WHERE path='/old' AND size IS NULL AND revision IS NULL"
        )?.exists([])?);
        Ok(())
    }

    #[test]
    fn partial_history_promotes_only_the_matching_revision_and_refreshes_time() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        let db = cache.db.lock();
        let mut item = Item {
            size: 500,
            version: Some(Version {
                id: "a".into(),
                etag: "first".into(),
            }),
            folder: false,
            content: None,
            has_thumbnail: None,
            shared: false,
            modified: UNIX_EPOCH,
        };
        let mut partial = DownloadEvent::new("/file", &item, 50, 100);
        partial.at -= 60;
        partial.save(&db)?;
        partial.save(&db)?;
        let full = DownloadEvent::new("/file", &item, item.size, 0);
        item.version.as_mut().unwrap().etag = "second".into();
        DownloadEvent::new("/file", &item, 50, 100).save(&db)?;
        full.save(&db)?;
        partial.save(&db)?;
        full.save(&db)?;
        let rows = db
            .prepare("SELECT operation,size,at FROM sync_history ORDER BY operation")?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], ("download".into(), 500, full.at));
        assert_eq!(rows[1].0, "partial");
        Ok(())
    }

    #[test]
    fn recreated_folder_keeps_timestamp_before_flush() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.db.lock().execute_batch(
            "INSERT OR IGNORE INTO pending_dirs VALUES('/a','/',unixepoch(),'queued');
             DELETE FROM pending_dirs;
             INSERT OR IGNORE INTO pending_dirs VALUES('/a','/',unixepoch(),'queued');",
        )?;
        cache.flush_times()?;
        assert!(
            cache
                .db
                .lock()
                .prepare("SELECT 1 FROM sync_times WHERE path='/a' AND at>0")?
                .exists([])?
        );
        Ok(())
    }

    #[test]
    fn history_write_failures_do_not_block_startup_or_upload_publication() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        let file = cache.acquire(&drive, "/save", None, true, true)?;
        file.write_all_at(b"saved", 0)?;
        cache.enqueue("/save", &file, None)?;
        cache.release("/save")?;
        cache.flush_times()?;
        cache.db.lock().execute_batch(
            "CREATE TRIGGER fail_times BEFORE DELETE ON sync_times BEGIN SELECT RAISE(ABORT,'busy'); END;
             CREATE TRIGGER fail_record BEFORE INSERT ON sync_history BEGIN SELECT RAISE(ABORT,'busy'); END;"
        )?;
        cache.upload(&drive, "/save")?;
        assert!(cache.pending()?.is_empty());
        assert!(cache.flush_times().is_err());
        assert!(
            !cache
                .db
                .lock()
                .prepare("SELECT 1 FROM temp.time_changes")?
                .exists([])?
        );
        cache
            .db
            .lock()
            .execute_batch("DROP TABLE sync_history; CREATE TABLE sync_history(bad_schema);")?;
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        assert!(cache.pending()?.is_empty());
        Ok(())
    }

    #[test]
    fn last_cached_bytes_need_no_range_worker() -> Result<()> {
        let mut window = Window {
            download: DownloadCoverage {
                retrieved: 4,
                read: Ranges {
                    read_through: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
            current: Some(Extent {
                start: 0,
                size: 4,
                data: RangeData::Memory(Preview {
                    bytes: vec![1, 2, 3, 4],
                    budget: None,
                }),
            }),
        };
        assert_eq!(window.read_cached(2, 2, 4)?, Some(vec![3, 4]));
        assert!(window.download.take_download(4));
        Ok(())
    }

    #[test]
    fn fragmented_downloads_never_report_unread_gaps_as_complete() {
        for runs in [129, 4096, 4097] {
            let mut window = DownloadCoverage {
                retrieved: 1,
                ..Default::default()
            };
            for i in 0..runs {
                window.delivered(i * 2 + 1, 1);
            }
            for i in 0..runs {
                assert!(!window.take_download(runs * 2));
                window.delivered(i * 2, 1);
            }
            assert_eq!(window.take_download(runs * 2), runs <= 4096);
        }
    }

    #[test]
    fn reordered_reads_must_cover_every_byte_and_complete_only_once() {
        let mut window = DownloadCoverage {
            retrieved: 1,
            ..Default::default()
        };
        for (start, len) in [(80, 20), (40, 20), (55, 30), (0, 30), (0, 30)] {
            window.delivered(start, len);
            assert!(!window.take_download(100));
        }
        window.delivered(30, 10);
        assert!(window.take_download(100));
        window.delivered(0, 100);
        assert!(!window.take_download(100));
        let mut cached = DownloadCoverage::default();
        cached.delivered(0, 100);
        assert!(!cached.take_download(100));
    }

    #[test]
    fn publishing_an_upload_commits_the_durable_journal_only_once() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&tmp.path().join("state"), 1024)?;
        cache.bind(&drive)?;
        let file = cache.acquire(&drive, "/save", None, true, true)?;
        file.write_all_at(b"saved", 0)?;
        cache.enqueue("/save", &file, None)?;
        cache.release("/save")?;
        let item = cache.transfer(&drive, "/save")?;

        let count = Arc::new(AtomicU64::new(0));
        let commits = count.clone();
        cache.db.lock().commit_hook(Some(move || {
            commits.fetch_add(1, Relaxed);
            false
        }))?;
        cache.commit_upload("/save", &item)?;
        assert_eq!(count.load(Relaxed), 1);
        assert!(cache.pending()?.is_empty());
        assert!(cache.lookup.lock().prepare(
            "SELECT 1 FROM sync_history WHERE operation='upload' AND path='/save' AND size=5"
        )?.exists([])?);
        Ok(())
    }

    #[test]
    fn only_successful_uploads_enter_history_and_survive_restart() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        for path in ["/cancel", "/conflict", "/success"] {
            let file = cache.acquire(&drive, path, None, true, true)?;
            file.write_all_at(b"saved", 0)?;
            cache.enqueue(path, &file, None)?;
            cache.release(path)?;
        }
        assert!(cache.cancel_creation("/cancel")?);
        fs::write(drive.0.join("conflict"), b"other")?;
        assert!(cache.upload(&drive, "/conflict").is_err());
        cache.upload(&drive, "/success")?;
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        let db = cache.db.lock();
        let pending: Vec<String> = db
            .prepare("SELECT path FROM sync_times WHERE at>0")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(pending, ["/conflict"]);
        let completed: Vec<String> = db
            .prepare("SELECT path FROM sync_history WHERE operation='upload' AND at>0")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(completed, ["/success"]);
        Ok(())
    }

    #[test]
    fn repeated_saves_refresh_one_upload_without_evicting_other_activity() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        cache.db.lock().execute_batch(
            "DROP TRIGGER replace_upload_history;
             INSERT INTO sync_history(operation,path,size,at) VALUES
                ('download','/note',1,unixepoch()-60),
                ('upload','/note',2,unixepoch()-60),
                ('upload','/note',3,unixepoch()-60);",
        )?;
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        let db = cache.db.lock();
        let uploads = || {
            db.query_row(
                "SELECT count(*),max(size) FROM sync_history WHERE operation='upload' AND path='/note'",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
        };
        assert_eq!(uploads()?, (1, 3));
        for n in 0..98 {
            cache.completed(&db, "upload", &format!("/{n}/note"), None);
        }
        cache.completed_size(&db, "upload", "/note", None, Some(4));
        assert_eq!(uploads()?, (1, 4));
        let upload_paths: i64 = db.query_row(
            "SELECT count(DISTINCT path) FROM sync_history WHERE operation='upload'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(upload_paths, 99);
        assert!(
            db.prepare("SELECT 1 FROM sync_history WHERE operation='download' AND path='/note'")?
                .exists([])?
        );
        let newest: String = db.query_row(
            "SELECT path FROM sync_history ORDER BY at DESC,id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(newest, "/note");
        Ok(())
    }

    #[test]
    fn history_expires_and_caps_repeated_operations_even_in_one_second() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        let db = cache.db.lock();
        for n in 0..104 {
            cache.completed(&db, "move", &format!("/{n}"), Some("/old"));
        }
        let count = || {
            db.query_row("SELECT count(*) FROM sync_history", [], |row| {
                row.get::<_, i64>(0)
            })
        };
        assert_eq!(count()?, 100);
        let oldest: String = db.query_row(
            "SELECT path FROM sync_history ORDER BY id LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(oldest, "/4");
        db.execute("UPDATE sync_history SET at=unixepoch()-86401", [])?;
        cache.completed(&db, "pin", "/new", None);
        assert_eq!(count()?, 1);
        Ok(())
    }
}
