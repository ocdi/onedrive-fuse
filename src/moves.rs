//! Write-back for clean file moves. Keep the remote source and its version
//! until a conditional rename is confirmed. Replacements also retain the
//! destination version and a complete source copy for conditional upload.
use crate::{
    cache::Cache,
    drive::{Drive, Item, Listing, Replacement, Version, error, split},
    scope,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::io;

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS pending_moves (
            path TEXT PRIMARY KEY, source TEXT NOT NULL UNIQUE,
            parent TEXT NOT NULL, source_parent TEXT NOT NULL,
            item BLOB NOT NULL, parent_id TEXT, state TEXT NOT NULL, replacement BLOB
        );
        CREATE INDEX IF NOT EXISTS move_destination ON pending_moves(parent);
        CREATE INDEX IF NOT EXISTS move_origin ON pending_moves(source_parent);
        UPDATE pending_moves SET state='pending' WHERE state='moving';",
    )?;
    if !db.column_exists(None, "pending_moves", "replacement")? {
        db.execute("ALTER TABLE pending_moves ADD COLUMN replacement BLOB", [])?;
    }
    Ok(())
}

pub struct PendingMove {
    pub source: String,
    pub path: String,
    pub state: String,
}

pub(crate) fn pending(db: &Connection) -> Result<Vec<PendingMove>> {
    // A newer CLI may be reading an older live mount.
    if !db.table_exists(None, "pending_moves")? {
        return Ok(Vec::new());
    }
    Ok(db
        .prepare("SELECT source,path,state FROM pending_moves ORDER BY path")?
        .query_map([], |row| {
            Ok(PendingMove {
                source: row.get(0)?,
                path: row.get(1)?,
                state: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) enum View {
    Hidden,
    Destination(Item),
}

pub(crate) fn overlay(db: &Connection, dir: &str, entries: &mut Listing) -> Result<()> {
    let mut stmt = db.prepare_cached("SELECT source FROM pending_moves WHERE source_parent=?")?;
    for row in stmt.query_map([dir], |row| row.get::<_, String>(0))? {
        entries.remove(split(&row?).1);
    }
    let mut stmt = db.prepare_cached("SELECT path,item FROM pending_moves WHERE parent=?")?;
    for row in stmt.query_map([dir], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })? {
        let (path, bytes) = row?;
        entries.insert(split(&path).1.into(), serde_json::from_slice(&bytes)?);
    }
    Ok(())
}

impl Cache {
    pub fn pending_moves(&self) -> Result<Vec<PendingMove>> {
        pending(&self.lookup.lock())
    }

    pub(crate) fn move_view(&self, path: &str) -> Result<Option<View>> {
        let db = self.lookup.lock();
        let mut stmt = db.prepare_cached(
            "SELECT CASE WHEN path=?1 THEN item END FROM pending_moves WHERE path=?1 OR source=?1",
        )?;
        Ok(
            match stmt
                .query_row([path], |row| row.get::<_, Option<Vec<u8>>>(0))
                .optional()?
            {
                Some(Some(bytes)) => Some(View::Destination(serde_json::from_slice(&bytes)?)),
                Some(None) => Some(View::Hidden),
                None => None,
            },
        )
    }

    pub(crate) fn move_source(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .lookup
            .lock()
            .prepare_cached("SELECT source FROM pending_moves WHERE path=?")?
            .query_row([path], |row| row.get(0))
            .optional()?)
    }

    // Only names are needed here. Building the full overlay would open
    // every unsynced file in the directory for each title change.
    pub(crate) fn check_pending_names(
        &self,
        dir: &str,
        clashes: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let db = self.lookup.lock();
        let mut stmt = db.prepare_cached(
            "SELECT path FROM pending_moves WHERE parent=?1
             UNION ALL SELECT path FROM pending_dirs WHERE parent=?1
             UNION ALL SELECT path FROM files WHERE parent=?1 AND state!='clean'",
        )?;
        let mut rows = stmt.query([dir])?;
        while let Some(row) = rows.next()? {
            if clashes(split(row.get_ref(0)?.as_str()?).1) {
                bail!(error(libc::EEXIST));
            }
        }
        Ok(())
    }

    /// Find a same-folder rename holding either name. A dependent operation
    /// can advance its timer and wait without holding the namespace.
    pub(crate) fn rename_destination(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .lookup
            .lock()
            .prepare_cached(
                "SELECT path FROM pending_moves WHERE (path=?1 OR source=?1)
                 AND parent=source_parent AND state IN ('queued','moving')",
            )?
            .query_row([path], |r| r.get(0))
            .optional()?)
    }

    /// The caller holds the exclusive namespace and has excluded an active
    /// worker. Keep the original remote identity across partial title edits.
    pub(crate) fn retarget_rename(&self, from: &str, to: &str) -> Result<bool> {
        ensure!(
            split(from).0 == split(to).0 && from != to,
            "Expected a rename"
        );
        self.require_clean(to)?;
        self.discard(to)?;
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let Some(bytes) = tx
            .query_row(
                "UPDATE pending_moves SET path=? WHERE path=? AND parent=source_parent
                 AND state='queued' AND replacement IS NULL RETURNING item",
                params![to, from],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        let item: Item = serde_json::from_slice(&bytes)?;
        let version = item.version.context("Missing rename version")?;
        Self::rekey(&tx, from, to, &version, &version)?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn queue_move(
        &self,
        from: &str,
        to: &str,
        item: &Item,
        parent_id: Option<&str>,
    ) -> Result<()> {
        let (src, dst) = (split(from).0, split(to).0);
        ensure!(
            !item.folder && from != to && self.relative(from)? != "/" && self.relative(to)? != "/",
            "Expected a file move within this mount"
        );
        let version = item.version.as_ref().context("Missing source version")?;
        // Caller checked both names under the namespace lock. A pending
        // parent supplies its ID atomically when the worker publishes it.
        ensure!(
            dst == self.root() || parent_id.is_some() || self.pending_folder(dst)?,
            "Missing destination folder identity"
        );
        // A stale clean copy of a formerly occupied destination is disposable.
        self.discard(to)?;
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO pending_moves VALUES(?,?,?,?,?,?,'queued',NULL)",
            params![to, from, dst, src, serde_json::to_vec(item)?, parent_id],
        )?;
        Self::rekey(&tx, from, to, version, version)?;
        tx.commit()?;
        event!("write-back move queued");
        Ok(())
    }

    /// Only a worker handling this destination or the exclusive `sync`
    /// command may issue a move. Never retry a lost PATCH blindly.
    pub(crate) fn transfer_move(
        &self,
        drive: &dyn Drive,
        path: &str,
        manual: bool,
    ) -> Result<(String, Version, Item, bool)> {
        self.require_parent(path)?;
        let (from, bytes, parent_id, state, replacement) = {
            let db = self.db.lock();
            let row = db.query_row(
                "SELECT source,item,parent_id,state,replacement FROM pending_moves WHERE path=?",
                [path],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<Vec<u8>>>(4)?,
                    ))
                },
            )?;
            ensure!(row.3 == "queued" || manual, "Review pending move with sync");
            db.execute(
                "UPDATE pending_moves SET state='moving' WHERE path=?",
                [path],
            )?;
            row
        };
        let replacing = replacement.is_some();
        let can_defer = !manual && !replacing && state == "queued";
        let result = (|| {
            let original: Item = serde_json::from_slice(&bytes)?;
            let v = original.version.context("Missing move version")?;
            let to = self.relative(path)?;
            if state != "queued" {
                let (dir, name) = split(to);
                if let Some(found) = drive.list(dir)?.remove(name) {
                    if found.folder || !found.version.as_ref().is_some_and(|new| new.id == v.id) {
                        bail!(error(libc::EEXIST));
                    }
                    // The server may have edited the item again since the
                    // lost response. Don't give cached bytes its new eTag.
                    return Ok((from, v, found, false));
                }
            }
            ensure!(
                split(to).0 == "/" || parent_id.is_some(),
                "Missing move parent"
            );
            let src = self.relative(&from)?;
            if let Some(bytes) = replacement {
                // A PATCH cannot check both eTags. Reuse the conditional
                // replace-and-recycle path, only for the approved target.
                let target: Version = serde_json::from_slice(&bytes)?;
                if let Some(id) = parent_id {
                    let folder = drive.existing_folder(split(to).0)?;
                    if !folder.version.is_some_and(|version| version.id == id) {
                        bail!(error(libc::ESTALE));
                    }
                }
                let blob: String = self.lookup.lock().query_row(
                    "SELECT blob FROM files WHERE path=? AND id=? AND etag=? AND state='clean'",
                    params![path, v.id, v.etag],
                    |r| r.get(0),
                )?;
                let contents = self.blobs.join(blob);
                ensure!(
                    contents.metadata()?.len() == original.size,
                    "Incomplete replacement copy"
                );
                let moved = drive.rename(
                    src,
                    to,
                    &v,
                    Some(Replacement {
                        target: &target,
                        contents: &contents,
                    }),
                )?;
                ensure!(
                    !moved.folder && moved.size == original.size,
                    "Unexpected replacement"
                );
                return Ok((from, v, moved, true));
            }
            let moved = drive.move_file(src, to, &v, parent_id.as_deref())?;
            ensure!(
                !moved.folder && moved.version.as_ref().is_some_and(|new| new.id == v.id),
                "Unexpected file move result"
            );
            Ok((from, v, moved, true))
        })();
        if let Err(err) = &result
            && err.is::<crate::drive::NamespaceDeferred>()
        {
            // A replacement may already have updated the destination before
            // the source DELETE was blocked. Keep it for manual inspection.
            if !can_defer {
                self.move_failed(path, err);
                return Err(error(libc::ENETDOWN).context("Move needs verification"));
            }
            ensure!(
                self.db.lock().execute(
                    "UPDATE pending_moves SET state='queued' WHERE path=? AND state='moving'",
                    [path],
                )? == 1,
                "Missing move reservation"
            );
            return result;
        }
        result.inspect_err(|err| {
            // An ordinary move never needs the contents. On collision try
            // to retain a complete, verified copy even if only a thumbnail
            // was cached. A stale or unreachable source must never displace
            // the version and ranges already in the journal.
            // Replacements already own a complete copy. Reopening and
            // releasing it here would unpin an existing reader's handle.
            if !replacing
                && is_conflict(err)
                && let Ok(item) = serde_json::from_slice::<Item>(&bytes)
            {
                match self.acquire(drive, path, Some(&item), false, true) {
                    Ok(_) => {
                        let _ = self.release(path);
                    }
                    Err(_) => {
                        event!("move conflict: complete source unavailable; retaining cached data")
                    }
                }
            }
            self.move_failed(path, err)
        })
    }

    pub(crate) fn move_failed(&self, path: &str, err: &anyhow::Error) {
        let state = if is_conflict(err) {
            "conflict"
        } else {
            "pending"
        };
        let _ = self.db.lock().execute(
            "UPDATE pending_moves SET state=? WHERE path=?",
            params![state, path],
        );
        event!("write-back move {state}; check status");
    }

    pub(crate) fn commit_move(&self, path: &str, moved: &Item, confirmed: bool) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let (from, bytes): (String, Vec<u8>) = tx.query_row(
            "DELETE FROM pending_moves WHERE path=? AND state='moving' RETURNING source,item",
            [path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let original: Item = serde_json::from_slice(&bytes)?;
        let old = original.version.context("Missing move version")?;
        let new = moved.version.as_ref().context("Missing moved version")?;
        if confirmed {
            Self::rekey(&tx, path, path, &old, new)?;
        }
        Self::remove_member(&tx, &from, &old)?;
        Self::store_member(&tx, path, moved)?;
        tx.commit()?;
        self.completed_size(
            &db,
            "move",
            path,
            Some(&from),
            (!moved.folder).then_some(moved.size),
        );
        event!("write-back move committed");
        Ok(())
    }

    pub(crate) fn remove_member(
        tx: &rusqlite::Transaction<'_>,
        from: &str,
        old: &Version,
    ) -> Result<()> {
        let (dir, name) = split(from);
        if let Some(bytes) = tx
            .query_row("SELECT listing FROM directories WHERE path=?", [dir], |r| {
                r.get::<_, Vec<u8>>(0)
            })
            .optional()?
        {
            let mut listing: Listing = serde_json::from_slice(&bytes)?;
            remove_source(&mut listing, name, old);
            tx.execute(
                "UPDATE directories SET listing=? WHERE path=?",
                params![serde_json::to_vec(&listing)?, dir],
            )?;
            tx.execute(
                "DELETE FROM members WHERE parent=? AND name=? AND id=?",
                params![dir, name, old.id],
            )?;
        }
        Ok(())
    }

    pub fn sync_move(&self, drive: &dyn Drive, path: &str) -> Result<()> {
        let (_, _, moved, confirmed) = self.transfer_move(drive, path, true)?;
        self.commit_move(path, &moved, confirmed)
            .inspect_err(|err| self.move_failed(path, err))
    }

    /// Forget only the local intent; never undo a possibly completed remote
    /// operation. Force both directories to be re-read before showing them.
    pub fn cancel_move(&self, path: &str) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        // Setup cannot switch folders with a pending move. Cancellation
        // must remain available if that move blocks online recovery.
        let path = scope::absolute(&scope::selected(&tx)?, path)?;
        let source: String = tx
            .query_row(
                "DELETE FROM pending_moves WHERE path=? RETURNING source",
                [&path],
                |r| r.get(0),
            )
            .optional()?
            .context("No pending move to that destination")?;
        tx.execute(
            "UPDATE directories SET checked=-2 WHERE path IN (?,?)",
            params![split(&source).0, split(&path).0],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn is_conflict(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error),
        Some(libc::EEXIST | libc::ESTALE | libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
    )
}

pub(crate) fn remove_source(listing: &mut Listing, name: &str, old: &Version) {
    // A concurrent refresh may have found a new occupant of the old name.
    if listing
        .get(name)
        .and_then(|i| i.version.as_ref())
        .map(|v| &v.id)
        == Some(&old.id)
    {
        listing.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::Local;
    use std::{fs, time::Duration};

    #[test]
    fn renamed_title_survives_restart_and_preserves_the_original_version() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir_all(drive.0.join("vault"))?;
        fs::write(drive.0.join("vault/note"), "original")?;
        let open = || -> Result<_> {
            let cache = Cache::open(&tmp.path().join("state"), 0)?;
            cache.bind(&drive)?;
            Ok(cache)
        };
        let cache = open()?;
        let root = drive.list("/")?;
        let parent = &root["vault"].version.as_ref().unwrap().id;
        let notes = drive.list("/vault")?;
        cache.store_directory("/", &root)?;
        cache.store_directory("/vault", &notes)?;
        cache.queue_move("/vault/note", "/vault/part", &notes["note"], Some(parent))?;
        assert!(cache.retarget_rename("/vault/part", "/vault/title")?);
        drop(cache);

        let cache = open()?;
        let mut visible = notes.clone();
        cache.overlay("/vault", &mut visible)?;
        assert_eq!(visible.len(), 1);
        assert_eq!(visible["title"].version, notes["note"].version);
        assert_eq!(
            cache.move_source("/vault/title")?.as_deref(),
            Some("/vault/note")
        );
        fs::write(drive.0.join("vault/note"), "changed elsewhere")?;
        assert!(cache.sync_move(&drive, "/vault/title").is_err());
        assert_eq!(cache.pending_moves()?[0].state, "conflict");
        assert_eq!(fs::read(drive.0.join("vault/note"))?, b"changed elsewhere");
        assert!(!drive.0.join("vault/title").exists());
        Ok(())
    }

    #[test]
    fn crash_before_or_after_remote_move_recovers_the_same_item() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir_all(drive.0.join("dir"))?;
        fs::write(drive.0.join("a"), "data")?;
        let open = || -> Result<_> {
            let cache = Cache::open(&root, 0)?;
            cache.bind(&drive)?;
            Ok(cache)
        };
        let cache = open()?;
        let listed = drive.list("/")?;
        cache.store_directory("/", &listed)?;
        cache.store_directory("/dir", &Listing::new())?;
        let id = &listed["dir"].version.as_ref().unwrap().id;
        cache.queue_move("/a", "/dir/a", &listed["a"], Some(id))?;
        drop(cache);
        let cache = open()?;
        assert_eq!(cache.pending_moves()?[0].state, "queued");
        cache.transfer_move(&drive, "/dir/a", false)?;
        drop(cache); // lost the PATCH response
        fs::write(drive.0.join("a"), "new occupant")?;
        fs::write(drive.0.join("dir/a"), "updated on another device")?;
        let cache = open()?;
        assert_eq!(cache.pending_moves()?[0].state, "pending");
        cache.store_directory("/", &drive.list("/")?)?;
        cache.sync_move(&drive, "/dir/a")?;
        assert!(cache.pending_moves()?.is_empty());
        assert_eq!(
            cache.directory("/", Duration::MAX)?.unwrap().1["a"].size,
            12
        );
        assert_eq!(
            cache.directory("/dir", Duration::MAX)?.unwrap().1["a"].size,
            25
        );
        assert_eq!(fs::read(drive.0.join("a"))?, b"new occupant");
        Ok(())
    }

    #[test]
    fn replaced_parent_conflict_protects_the_cached_file_across_restart_and_clear() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir_all(drive.0.join("dir"))?;
        fs::write(drive.0.join("a"), "ours")?;
        let root = tmp.path().join("state");
        let cache = Cache::open(&root, 0)?;
        cache.bind(&drive)?;
        let listed = drive.list("/")?;
        let id = &listed["dir"].version.as_ref().unwrap().id;
        cache.queue_move("/a", "/dir/a", &listed["a"], Some(id))?;
        fs::rename(drive.0.join("dir"), drive.0.join("other"))?;
        fs::create_dir(drive.0.join("dir"))?;
        assert!(cache.sync_move(&drive, "/dir/a").is_err());
        assert!(!drive.0.join("dir/a").exists());
        drop(cache);
        let cache = Cache::open(&root, 0)?;
        cache.bind(&drive)?;
        assert_eq!(cache.pending_moves()?[0].state, "conflict");
        assert_eq!(cache.clear_clean()?, 0);
        let file = cache.cached("/dir/a", Some(&listed["a"]), false)?.unwrap();
        assert_eq!(io::read_to_string(file)?, "ours");
        cache
            .db
            .lock()
            .execute("INSERT INTO setup_pending VALUES(1)", [])?;
        cache.cancel_move("/dir/a")?;
        assert!(cache.pending_moves()?.is_empty());
        assert_eq!(fs::read(drive.0.join("a"))?, b"ours");
        Ok(())
    }
}
