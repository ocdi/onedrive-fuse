//! Durable, version-bound write-back deletes. A directory becomes eligible
//! only after every immediate child has finished. Never issue a recursive
//! delete to implement a local rmdir.
use crate::{
    cache::Cache,
    drive::{Drive, Version, error, split},
};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::io;

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS pending_deletes (
            path TEXT PRIMARY KEY, parent TEXT NOT NULL, folder INTEGER NOT NULL,
            id TEXT NOT NULL, etag TEXT NOT NULL, state TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS delete_parent ON pending_deletes(parent);
         CREATE INDEX IF NOT EXISTS recycling_paths ON pending_deletes(path) WHERE state='recycling';
         CREATE TABLE IF NOT EXISTS delete_notices (
            path TEXT PRIMARY KEY, reason TEXT NOT NULL, at INTEGER NOT NULL
         );
         DELETE FROM delete_notices WHERE at<unixepoch()-86400;",
    )?;
    // A crash after sending DELETE may have lost the response. Never replay
    // that request against an item the user might have since restored.
    let interrupted = db
        .prepare("SELECT path FROM pending_deletes WHERE state IN ('deleting','recycling')")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !interrupted.is_empty() {
        let tx = db.unchecked_transaction()?;
        for path in interrupted {
            cancel(&tx, &path, "unknown")?;
        }
        tx.commit()?;
    }
    Ok(())
}

pub struct PendingDelete {
    pub path: String,
    pub folder: bool,
    pub state: String,
}

pub(crate) fn pending(db: &Connection) -> Result<Vec<PendingDelete>> {
    if !db.table_exists(None, "pending_deletes")? {
        return Ok(Vec::new());
    }
    // Reverse lexical order puts every descendant before its ancestors.
    Ok(db
        .prepare("SELECT path,folder,state FROM pending_deletes ORDER BY path DESC")?
        .query_map([], |r| {
            Ok(PendingDelete {
                path: r.get(0)?,
                folder: r.get(1)?,
                state: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) struct Delete {
    pub folder: bool,
    pub version: Version,
}

impl Delete {
    pub fn send(&self, drive: &dyn Drive, path: &str) -> Result<()> {
        if self.folder {
            drive.remove_dir(path, &self.version)
        } else {
            drive.remove_file(path, &self.version)
        }
    }
}

fn cancel(tx: &Transaction<'_>, mut path: &str, mut reason: &str) -> Result<Vec<String>> {
    let mut restored = Vec::new();
    while tx.execute("DELETE FROM pending_deletes WHERE path=?", [path])? != 0 {
        let parent = split(path).0;
        tx.execute(
            "INSERT OR REPLACE INTO delete_notices VALUES(?,?,unixepoch())",
            [path, reason],
        )?;
        // Re-read both membership and contents. The remote name could now
        // point at a replacement, or the folder may have gained children.
        tx.execute(
            "UPDATE directories SET checked=-2 WHERE path IN (?,?)",
            [path, parent],
        )?;
        restored.push(path.to_owned());
        path = parent;
        reason = "child";
    }
    tx.execute(
        "DELETE FROM delete_notices WHERE rowid NOT IN
        (SELECT rowid FROM delete_notices ORDER BY at DESC,rowid DESC LIMIT 100)",
        [],
    )?;
    Ok(restored)
}

impl Cache {
    pub fn pending_deletes(&self) -> Result<Vec<PendingDelete>> {
        pending(&self.lookup.lock())
    }

    pub(crate) fn deleting(&self, path: &str) -> Result<bool> {
        Ok(self
            .lookup
            .lock()
            .prepare_cached("SELECT 1 FROM pending_deletes WHERE path=?")?
            .exists([path])?)
    }

    pub(crate) fn delete_ready(&self, path: &str) -> Result<bool> {
        Ok(self
            .lookup
            .lock()
            .prepare_cached(
                "SELECT 1 FROM pending_deletes WHERE path=?1 AND state='queued'
             AND NOT EXISTS(SELECT 1 FROM pending_deletes WHERE parent=?1)",
            )?
            .exists([path])?)
    }

    pub(crate) fn queue_delete(&self, path: &str, folder: bool, version: &Version) -> Result<()> {
        self.queue_delete_with_size(path, folder, version, None)
    }

    pub(crate) fn queue_delete_with_size(
        &self,
        path: &str,
        folder: bool,
        version: &Version,
        size: Option<u64>,
    ) -> Result<()> {
        self.reserve_delete(path, folder, version, "queued", size)
    }

    // Reserve directly in the in-flight state: an explicit whole-tree action
    // is never eligible for a write-back timer or replay on the next mount.
    pub(crate) fn reserve_tree(&self, path: &str, version: &Version) -> Result<()> {
        self.reserve_delete(path, true, version, "recycling", None)
    }

    fn reserve_delete(
        &self,
        path: &str,
        folder: bool,
        version: &Version,
        state: &str,
        size: Option<u64>,
    ) -> Result<()> {
        ensure!(
            self.relative(path)? != "/" && !version.id.is_empty(),
            "Invalid deletion target"
        );
        if !folder && matches!(version.etag.trim(), "" | "*") {
            bail!(error(libc::ESTALE));
        }
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO pending_deletes VALUES(?,?,?,?,?,?)",
            params![path, split(path).0, folder, version.id, version.etag, state],
        )?;
        tx.execute("DELETE FROM delete_notices WHERE path=?", [path])?;
        tx.commit()?;
        // Keep display metadata outside the durable deletion transaction.
        if let Some(size) = size.and_then(|n| i64::try_from(n).ok()) {
            let _ = db.execute(
                "INSERT OR REPLACE INTO sync_delete_sizes VALUES(?,?,?,?)",
                params![path, version.id, version.etag, size],
            );
        }
        event!("write-back delete queued folder={folder}");
        Ok(())
    }

    pub(crate) fn claim_delete(&self, path: &str) -> Result<Option<Delete>> {
        Ok(self
            .db
            .lock()
            .prepare_cached(
                "UPDATE pending_deletes SET state='deleting' WHERE path=?1 AND state='queued'
             AND NOT EXISTS(SELECT 1 FROM pending_deletes WHERE parent=?1)
             RETURNING folder,id,etag",
            )?
            .query_row([path], |r| {
                Ok(Delete {
                    folder: r.get(0)?,
                    version: Version {
                        id: r.get(1)?,
                        etag: r.get(2)?,
                    },
                })
            })
            .optional()?)
    }

    pub(crate) fn defer_delete(&self, path: &str) -> Result<()> {
        ensure!(
            self.db.lock().execute(
                "UPDATE pending_deletes SET state='queued' WHERE path=? AND state='deleting'",
                [path],
            )? == 1,
            "Missing delete reservation"
        );
        Ok(())
    }

    /// Atomically publish the result with the change to the visibility
    /// overlay. Return the cancelled paths for in-memory invalidation.
    pub(crate) fn finish_delete(
        &self,
        path: &str,
        job: &Delete,
        result: &Result<()>,
    ) -> Result<Vec<String>> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        if let Err(err) = result {
            let reason = match err
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error)
            {
                Some(libc::ENOTEMPTY) => "nonempty",
                Some(libc::EOPNOTSUPP) if job.folder => "unsupported",
                Some(libc::ESTALE | libc::EEXIST | libc::ENOTDIR) => "changed",
                Some(libc::EACCES | libc::EPERM) => "denied",
                _ => "unknown",
            };
            let restored = cancel(&tx, path, reason)?;
            tx.commit()?;
            event!("write-back delete cancelled reason={reason}");
            return Ok(restored);
        }
        ensure!(
            tx.execute(
                "DELETE FROM pending_deletes WHERE path=? AND state IN ('deleting','recycling')",
                [path]
            )? == 1,
            "Missing delete reservation"
        );
        Self::remove_member(&tx, path, &job.version)?;
        // A competing editor may have reclaimed the name before DELETE
        // returned. Never publish a fresh cached absence for an Office lock.
        if !job.folder && crate::fs::office_lock(path) {
            tx.execute(
                "UPDATE directories SET checked=-2 WHERE path=?",
                [split(path).0],
            )?;
        }
        if job.folder {
            tx.execute("UPDATE directories SET checked=-2 WHERE path=?1 OR (path>=?1||'/' AND path<?1||'0')", [path])?;
        }
        tx.commit()?;
        let size = if job.folder {
            None
        } else {
            db.query_row(
                "SELECT size FROM sync_delete_sizes WHERE path=? AND id=? AND etag=?",
                params![path, job.version.id, job.version.etag],
                |r| r.get::<_, i64>(0),
            )
            .ok()
            .and_then(|size| u64::try_from(size).ok())
        };
        Self::completed_size(
            &db,
            if job.folder {
                "delete_folder"
            } else {
                "delete"
            },
            path,
            None,
            size,
        );
        drop(db);
        if !job.folder && self.discard(path).is_err() {
            event!("removed file cache cleanup deferred");
        }
        event!("write-back delete committed folder={}", job.folder);
        Ok(Vec::new())
    }

    pub fn sync_deletes(&self, drive: &dyn Drive) -> Result<()> {
        let pending = self.pending_deletes()?;
        if pending.is_empty() {
            return Ok(());
        }
        self.bind(drive)?;
        let mut failed = false;
        for entry in pending {
            let path = &entry.path;
            let relative = self.relative(path)?;
            if let Some(job) = self.claim_delete(path)? {
                let result = job.send(drive, relative);
                self.finish_delete(path, &job, &result)?;
                failed |= result.is_err();
            }
        }
        ensure!(!failed, "Deletion cancelled; see status for details");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::Local;
    use std::fs;

    #[test]
    fn reopen_replays_only_unstarted_operations_and_cancel_is_branch_local() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir_all(drive.0.join("A/nested"))?;
        fs::create_dir_all(drive.0.join("AB"))?;
        fs::write(drive.0.join("A/nested/file"), "keep")?;
        fs::write(drive.0.join("AB/file"), "remove")?;
        {
            let cache = Cache::open(&state, 0)?;
            cache.bind(&drive)?;
            for dir in ["/", "/A", "/A/nested", "/AB"] {
                let mut items = drive.list(dir)?;
                cache.store_directory(dir, &items)?;
                for (name, item) in &items {
                    let path = format!("{}/{name}", dir.trim_end_matches('/'));
                    cache.queue_delete_with_size(
                        &path,
                        item.folder,
                        item.version.as_ref().unwrap(),
                        (!item.folder).then_some(item.size),
                    )?;
                }
                cache.overlay(dir, &mut items)?;
                assert!(items.is_empty());
            }
            assert!(cache.require_clean("/A").is_err());
            assert!(cache.claim_delete("/A")?.is_none());
            assert!(cache.claim_delete("/A/nested/file")?.is_some());
        }
        let cache = Cache::open(&state, 0)?;
        let report = Cache::live_report(&state)?;
        assert_eq!(report.delete_notices.len(), 3);
        assert_eq!(report.deletes.len(), 2);
        assert!(cache.browse_snapshot("/")?.is_none());
        cache.sync_deletes(&drive)?;
        assert_eq!(fs::read(drive.0.join("A/nested/file"))?, b"keep");
        assert!(!drive.0.join("AB").exists());
        assert!(cache.pending_deletes()?.is_empty());
        cache.flush_times()?;
        let db = cache.db.lock();
        assert_eq!(
            db.query_row(
                "SELECT size FROM sync_history WHERE operation='delete' AND path='/AB/file'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            6
        );
        assert!(!db.prepare("SELECT 1 FROM sync_delete_sizes")?.exists([])?);
        Ok(())
    }

    #[test]
    fn missing_content_tag_cancels_without_retry_and_explains_recovery() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        let v = Version {
            id: "folder".into(),
            etag: "version".into(),
        };
        cache.queue_delete("/empty", true, &v)?;
        let child = Version {
            id: "file".into(),
            etag: "file-version".into(),
        };
        cache.queue_delete("/empty/file", false, &child)?;
        assert!(cache.claim_delete("/empty")?.is_none());
        let file = cache.claim_delete("/empty/file")?.unwrap();
        cache.finish_delete("/empty/file", &file, &Ok(()))?;
        let job = cache.claim_delete("/empty")?.unwrap();
        let restored = cache.finish_delete("/empty", &job, &Err(error(libc::EOPNOTSUPP)))?;
        assert_eq!(restored, ["/empty"]);
        assert!(!cache.deleting("/empty")?);
        let report = Cache::live_report(&state)?;
        assert!(report.deletes.is_empty());
        assert_eq!(report.delete_notices.len(), 1);
        let (path, notice) = &report.delete_notices[0];
        assert_eq!(path, "/empty");
        assert!(notice.contains("Folder kept"));
        assert!(notice.contains("OneDrive Recycle Bin"));
        assert!(notice.contains("recycle the folder online"));
        cache.queue_delete("/empty", true, &v)?;
        assert!(Cache::live_report(&state)?.delete_notices.is_empty());
        Ok(())
    }
}
