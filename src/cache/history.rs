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
         CREATE TRIGGER IF NOT EXISTS trim_sync_history AFTER INSERT ON sync_history
         BEGIN
            DELETE FROM sync_history WHERE at < unixepoch()-86400 OR id <=
                (SELECT id FROM sync_history ORDER BY id DESC LIMIT 1 OFFSET 100);
         END;
         CREATE TABLE IF NOT EXISTS sync_times (
            journal TEXT NOT NULL, path TEXT NOT NULL, at INTEGER NOT NULL,
            PRIMARY KEY(journal,path)
         ) WITHOUT ROWID;
         CREATE TEMP TABLE time_changes (
            journal TEXT NOT NULL, path TEXT NOT NULL, at INTEGER,
            PRIMARY KEY(journal,path)
         ) WITHOUT ROWID;",
    )?;
    // Keep old journal layouts readable by older clients. Timestamp the
    // current state, never a cache hit, and leave pre-upgrade times unknown.
    for (table, columns, changed, pending) in [
        (
            "files",
            "state,path,blob",
            "old.state!=new.state OR old.blob!=new.blob",
            "new.state!='clean'",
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
    pub(crate) fn completed(db: &Connection, operation: &str, path: &str, source: Option<&str>) {
        if db
            .execute(
                "INSERT INTO sync_history(operation,path,source) VALUES(?,?,?)",
                params![operation, path, source],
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
                fetched: true,
                read_through: 2,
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
                fetched: true,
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
            fetched: true,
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
    fn history_expires_and_caps_repeated_operations_even_in_one_second() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        let db = cache.db.lock();
        for n in 0..104 {
            Cache::completed(&db, "move", &format!("/{n}"), Some("/old"));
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
        Cache::completed(&db, "pin", "/new", None);
        assert_eq!(count()?, 1);
        Ok(())
    }
}
