//! A local mkdir is durable before the kernel sees success. Pending folders
//! overlay remote snapshots, even if Graph or delta reports a name collision.
use crate::{
    cache::Cache,
    drive::{Drive, Item, Listing, error, split},
};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension};
use std::{
    io,
    time::{Duration, UNIX_EPOCH},
};

pub(crate) struct FolderClaim {
    unattempted: bool,
}

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS pending_dirs (
            path TEXT PRIMARY KEY, parent TEXT NOT NULL,
            created INTEGER NOT NULL, state TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS pending_dir_parent ON pending_dirs(parent);
        CREATE TABLE IF NOT EXISTS folder_parents(path TEXT PRIMARY KEY,id TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS confirmed_folders(path TEXT PRIMARY KEY,id TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS forget_confirmed_folder AFTER DELETE ON pending_dirs
            BEGIN DELETE FROM confirmed_folders WHERE path=old.path; END;
        CREATE TRIGGER IF NOT EXISTS forget_folder_parent AFTER DELETE ON pending_dirs
            BEGIN DELETE FROM folder_parents WHERE path=old.path; END;
        UPDATE pending_dirs SET state='pending' WHERE state='creating';
    ",
    )?;
    Ok(())
}

fn folder(created: i64) -> Item {
    Item {
        shared: false,
        content: None,
        has_thumbnail: None,
        folder: true,
        version: None,
        size: 0,
        modified: UNIX_EPOCH + Duration::from_secs(created.max(0) as u64),
    }
}

pub(crate) fn lookup(db: &Connection, path: &str) -> Result<Option<Item>> {
    Ok(db
        .query_row(
            "SELECT created FROM pending_dirs WHERE path=?",
            [path],
            |r| Ok(folder(r.get(0)?)),
        )
        .optional()?)
}

pub(crate) fn overlay(db: &Connection, parent: &str, entries: &mut Listing) -> Result<()> {
    let mut stmt = db.prepare("SELECT path,created FROM pending_dirs WHERE parent=?")?;
    for row in stmt.query_map([parent], |r| {
        Ok((r.get::<_, String>(0)?, folder(r.get(1)?)))
    })? {
        let (path, item) = row?;
        entries.insert(split(&path).1.into(), item);
    }
    Ok(())
}

pub(crate) fn pending(db: &Connection) -> Result<Vec<(String, String)>> {
    // A status command can be reading a database held by an older client.
    if !db.table_exists(None, "pending_dirs")? {
        return Ok(Vec::new());
    }
    Ok(db
        .prepare("SELECT path,state FROM pending_dirs ORDER BY path")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

impl Cache {
    pub fn pending_folders(&self) -> Result<Vec<(String, String)>> {
        pending(&self.lookup.lock())
    }

    pub(crate) fn pending_folder(&self, path: &str) -> Result<bool> {
        Ok(lookup(&self.lookup.lock(), path)?.is_some())
    }

    /// Also enforce this at the transfer boundary: sync, synchronous renames
    /// and recovered timers must all respect an unresolved ancestor.
    pub(crate) fn require_parent(&self, path: &str) -> Result<()> {
        // Probe the primary key for each ancestor, not every queued sibling.
        let db = self.lookup.lock();
        let mut pending = db.prepare_cached("SELECT 1 FROM pending_dirs WHERE path=?")?;
        let mut parent = split(path).0;
        while parent != "/" {
            if pending.exists([parent])? {
                bail!(error(libc::EBUSY).context("Parent folder hasn't synced yet"));
            }
            parent = split(parent).0;
        }
        Ok(())
    }

    pub(crate) fn queue_folder(&self, path: &str) -> Result<Item> {
        ensure!(self.relative(path)? != "/", "Cannot queue the mount root");
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let item = tx
            .query_row(
                "INSERT OR IGNORE INTO pending_dirs SELECT ?1,?2,unixepoch(),'queued'
             WHERE NOT EXISTS(SELECT 1 FROM files WHERE path=?1 AND state!='clean')
             RETURNING created",
                [path, split(path).0],
                |r| Ok(folder(r.get(0)?)),
            )
            .optional()?
            .ok_or_else(|| error(libc::EEXIST))?;
        if let Some(id) = self.observed_parent(&tx, path)? {
            tx.execute(
                "INSERT INTO folder_parents VALUES(?,?)",
                rusqlite::params![path, id],
            )?;
        }
        // Invalidate a previous occupant's snapshots. The binary range covers
        // the literal path/ prefix and lets SQLite use the path index.
        tx.execute(
            "UPDATE directories SET checked=-2 WHERE path=?1 OR (path>=?1||'/' AND path<?1||'0')",
            [path],
        )?;
        tx.commit()?;
        event!("write-back folder queued");
        Ok(item)
    }

    /// Cancel an empty local directory without recycling a remote item. An
    /// in-flight POST must finish before its outcome can be acted upon.
    pub(crate) fn cancel_folder(&self, path: &str) -> Result<bool> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let Some(state) = tx
            .query_row("SELECT state FROM pending_dirs WHERE path=?", [path], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
        else {
            return Ok(false);
        };
        if state == "creating" {
            bail!(error(libc::EBUSY));
        }
        let busy: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE state!='clean' AND instr(path,?1||'/')=1
             UNION ALL SELECT 1 FROM pending_dirs WHERE parent=?1
             UNION ALL SELECT 1 FROM pending_moves WHERE parent=?1 OR source_parent=?1
             UNION ALL SELECT 1 FROM local_dirs WHERE instr(path,?1||'/')=1)",
            [path],
            |r| r.get(0),
        )?;
        if busy {
            bail!(error(libc::ENOTEMPTY));
        }
        tx.execute("DELETE FROM pending_dirs WHERE path=?", [path])?;
        if state != "queued" {
            tx.execute(
                "UPDATE directories SET checked=-1 WHERE path=? AND checked>=0",
                [split(path).0],
            )?;
        }
        tx.commit()?;
        event!("write-back folder cancelled");
        Ok(true)
    }

    /// Reserve this name before releasing the namespace lock. An rmdir
    /// followed by another mkdir must not redirect an earlier worker.
    pub(crate) fn claim_folder(&self, path: &str) -> Result<Option<FolderClaim>> {
        self.relative(path)?;
        self.require_parent(path)?;
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let claim = tx.query_row(
            "SELECT state='queued' AND NOT EXISTS(SELECT 1 FROM confirmed_folders WHERE path=?1)
             FROM pending_dirs WHERE path=?1 AND state!='creating'",
            [path],
            |row| Ok(FolderClaim { unattempted: row.get(0)? }),
        ).optional()?;
        if claim.is_some() {
            tx.execute(
                "UPDATE pending_dirs SET state='creating' WHERE path=?",
                [path],
            )?;
        }
        tx.commit()?;
        Ok(claim)
    }

    /// A lost POST response can mean the folder already exists. Always
    /// create exclusively; on a collision verify the exact folder and merge
    /// its remote listing underneath the local changes.
    pub(crate) fn reconcile_folder(
        &self,
        drive: &dyn Drive,
        path: &str,
        automatic: Option<FolderClaim>,
        publish: impl FnOnce(Item, Listing) -> Result<()>,
    ) -> Result<()> {
        let result = (|| -> Result<()> {
            let relative = self.relative(path)?;
            let parent = split(relative).0;
            let expected: Option<String> = self
                .lookup
                .lock()
                .query_row("SELECT id FROM folder_parents WHERE path=?", [path], |r| {
                    r.get(0)
                })
                .optional()?;
            if automatic.is_some() && parent != "/" && expected.is_none() {
                bail!("Cannot verify original folder; check status");
            }
            let check = || -> Result<()> {
                if let Some(id) = &expected {
                    drive.verify_folder(parent, id)?;
                }
                Ok(())
            };
            check().map_err(crate::drive::before_mutation)?;
            // Once we know the ID, a failed verification or publication
            // must never turn recovery back into a name-based merge.
            let confirmed: Option<String> = self
                .lookup
                .lock()
                .query_row(
                    "SELECT id FROM confirmed_folders WHERE path=?",
                    [path],
                    |r| r.get(0),
                )
                .optional()?;
            let (item, merge) = if let Some(id) = &confirmed {
                let item = drive.existing_folder(relative)?;
                if item.version.as_ref().is_none_or(|v| &v.id != id) {
                    bail!(error(libc::ESTALE));
                }
                (item, true)
            } else {
                match drive.create_folder_in(relative, expected.as_deref()) {
                    Ok(item) => (item, false),
                    Err(e) if errno(&e) == Some(libc::EEXIST) => {
                        check()?;
                        let item = drive.existing_folder(relative)?;
                        (item, true)
                    }
                    Err(e) => return Err(e),
                }
            };
            ensure!(
                item.folder && item.version.is_some(),
                "Missing remote folder identity"
            );
            let id = &item.version.as_ref().unwrap().id;
            if confirmed.is_none() {
                self.db.lock().execute(
                    "INSERT INTO confirmed_folders VALUES(?,?)",
                    rusqlite::params![path, id],
                )?;
            }
            let children = if merge {
                let children = drive.list(relative)?;
                drive.verify_folder(relative, id)?;
                children
            } else {
                Listing::new()
            };
            check()?;
            publish(item, children)
        })();
        if let Err(e) = &result {
            let state = if automatic.is_some_and(|claim| claim.unattempted)
                && e.is::<crate::drive::NamespaceDeferred>()
            {
                "queued"
            } else if matches!(
                errno(e),
                Some(libc::EEXIST | libc::ENOTDIR | libc::ESTALE | libc::ELOOP)
            ) {
                "conflict"
            } else {
                "pending"
            };
            self.db.lock().execute(
                "UPDATE pending_dirs SET state=? WHERE path=? AND state='creating'",
                [state, path],
            )?;
            event!("write-back folder {state}; children retained");
            if state != "queued" && e.is::<crate::drive::NamespaceDeferred>() {
                return Err(error(libc::ENETDOWN).context("Folder creation needs verification"));
            }
        }
        result
    }

    pub(crate) fn publish_folder(&self, path: &str, item: &Item, children: &Listing) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        Self::store_member(&tx, path, item)?;
        let mut reused = crate::cache::ReusedCopies::default();
        self.store_listing(&tx, path, children, &mut reused)?;
        if let Some(v) = &item.version {
            // The parent may never have been listed (e.g. a zero-TTL
            // mount queued this folder). Record the confirmed ID without
            // manufacturing a partial directory snapshot.
            let (dir, name) = split(path);
            tx.execute(
                "INSERT OR REPLACE INTO members VALUES(?,?,?,1)",
                rusqlite::params![dir, name, v.id],
            )?;
            tx.execute("INSERT OR IGNORE INTO folder_parents SELECT path,? FROM pending_dirs WHERE parent=?",rusqlite::params![v.id,path])?;
            tx.execute("INSERT OR IGNORE INTO creation_parents SELECT path,? FROM files WHERE parent=? AND id IS NULL",rusqlite::params![v.id,path])?;
        }
        tx.execute(
            "UPDATE pending_moves SET parent_id=? WHERE parent=? AND parent_id IS NULL",
            rusqlite::params![item.version.as_ref().map(|v| &v.id), path],
        )?;
        let removed = tx.execute(
            "DELETE FROM pending_dirs WHERE path=? AND state='creating'",
            [path],
        )?;
        ensure!(removed == 1, "Missing folder creation");
        reused.commit(tx, self)?;
        Self::completed(&db, "folder", path, None);
        self.remember_folder(path, item);
        event!("write-back folder committed");
        Ok(())
    }

    pub fn sync_folder(&self, drive: &dyn Drive, path: &str) -> Result<()> {
        if self.claim_folder(path)?.is_none() {
            return Ok(());
        }
        self.reconcile_folder(drive, path, None, |item, children| {
            self.publish_folder(path, &item, &children)
        })
    }
}

fn errno(err: &anyhow::Error) -> Option<i32> {
    err.downcast_ref::<io::Error>()
        .and_then(io::Error::raw_os_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::Local;
    use std::fs;

    #[test]
    fn confirmed_folder_is_not_merged_into_replacement_after_restart() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        cache.queue_folder("/new")?;
        cache.queue_folder("/new/private")?;
        let claim = cache.claim_folder("/new")?.unwrap();
        assert!(
            cache
                .reconcile_folder(&drive, "/new", Some(claim), |_, _| Err(error(
                    libc::ENETDOWN
                )))
                .is_err()
        );
        drop(cache);
        fs::rename(drive.0.join("new"), drive.0.join("original"))?;
        fs::create_dir(drive.0.join("new"))?;
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        assert_eq!(
            errno(&cache.sync_folder(&drive, "/new").unwrap_err()),
            Some(libc::ESTALE)
        );
        assert!(cache.sync_folder(&drive, "/new/private").is_err());
        assert!(!drive.0.join("new/private").exists());
        Ok(())
    }

    #[test]
    fn recovered_folder_binds_later_children_without_a_parent_snapshot() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let state = tmp.path().join("state");
        let mut cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        cache.use_listing_ids = false;
        cache.queue_folder("/new")?;
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        cache.sync_folder(&drive, "/new")?;
        assert!(cache.browse_snapshot("/")?.is_none());
        let path = "/new/file";
        let file = cache.acquire(&drive, path, None, true, true)?;
        cache.enqueue(path, &file, None)?;
        cache.release(path)?;
        crate::writeback::with_queue_retry(|| cache.upload(&drive, path))?;
        assert!(drive.0.join("new/file").exists());
        Ok(())
    }

    #[test]
    fn queued_subtree_rejects_replaced_ancestor_before_create_or_merge() -> Result<()> {
        for collision in [false, true] {
            let tmp = tempfile::tempdir()?;
            let drive = Local(tmp.path().join("remote"));
            fs::create_dir_all(drive.0.join("A"))?;
            let cache = Cache::open(&tmp.path().join("state"), 0)?;
            cache.bind(&drive)?;
            cache.store_directory("/", &drive.list("/")?)?;
            cache.queue_folder("/A/new")?;
            let path = "/A/new/file";
            let file = cache.acquire(&drive, path, None, true, true)?;
            cache.enqueue(path, &file, None)?;
            cache.release(path)?;
            fs::rename(drive.0.join("A"), drive.0.join("previous"))?;
            fs::create_dir_all(drive.0.join(if collision { "A/new" } else { "A" }))?;
            let claim = cache.claim_folder("/A/new")?.unwrap();
            assert!(
                cache
                    .reconcile_folder(&drive, "/A/new", Some(claim), |_, _| unreachable!())
                    .is_err()
            );
            assert_eq!(cache.pending_folders()?[0].1, "conflict");
            assert!(cache.upload(&drive, path).is_err());
            assert_eq!(drive.0.join("A/new").exists(), collision);
            assert!(!drive.0.join("A/new/file").exists());
        }
        Ok(())
    }

    #[test]
    fn lost_folder_response_recovers_by_merging_once() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let open = || -> Result<Cache> {
            let cache = Cache::open(&state, 0)?;
            cache.bind(&drive)?;
            Ok(cache)
        };
        let cache = open()?;
        cache.store_directory("/", &Listing::new())?;
        cache.queue_folder("/new")?;
        assert!(cache.claim_folder("/new")?.is_some());
        assert!(cache.claim_folder("/new")?.is_none());
        assert_eq!(
            errno(&cache.cancel_folder("/new").unwrap_err()),
            Some(libc::EBUSY)
        );
        // Graph created it, but the client exited before recording success.
        drive.mkdir("/new")?;
        fs::write(drive.0.join("new/other"), "other device")?;
        cache.queue_folder("/new/sub")?;
        assert!(cache.sync_folder(&drive, "/new/sub").is_err());
        assert!(!drive.0.join("new/sub").exists());
        drop(cache);

        let cache = open()?;
        assert_eq!(cache.pending_folders()?[0].1, "pending");
        assert!(cache.pin(&drive, "/").is_err());
        for (path, _) in cache.pending_folders()? {
            cache.sync_folder(&drive, &path)?;
        }
        assert!(cache.pending_folders()?.is_empty());
        assert!(cache.directory("/", Duration::MAX)?.unwrap().1["new"].folder);
        let children = cache.directory("/new", Duration::MAX)?.unwrap().1;
        assert!(children["sub"].folder);
        assert_eq!(children["other"].size, 12);
        assert_eq!(fs::read(drive.0.join("new/other"))?, b"other device");
        Ok(())
    }

    #[test]
    fn queue_only_replaces_its_own_subtree_and_survives_failed_create() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&drive)?;
        for path in ["/a%_", "/a%_/old", "/a%_2", "/axx/old"] {
            cache.store_directory(path, &Listing::new())?;
        }
        cache.queue_folder("/a%_")?;
        assert!(cache.directory("/a%_", Duration::MAX)?.is_none());
        assert!(cache.directory("/a%_/old", Duration::MAX)?.is_none());
        assert!(cache.directory("/a%_2", Duration::MAX)?.is_some());
        assert!(cache.directory("/axx/old", Duration::MAX)?.is_some());
        assert!(cache.sync_folder(&drive, "/a%_").is_err());
        assert!(cache.unsynced("/a%_")?.unwrap().folder);
        assert_eq!(cache.pending_folders()?[0].1, "pending");
        fs::create_dir(&drive.0)?;
        cache.sync_folder(&drive, "/a%_")?;
        assert!(drive.0.join("a%_").is_dir());
        assert!(
            cache
                .directory("/a%_", Duration::MAX)?
                .unwrap()
                .1
                .is_empty()
        );
        assert!(cache.directory("/", Duration::MAX)?.is_none());
        Ok(())
    }
}
