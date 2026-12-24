//! Remote-only directory snapshots. Local edits are overlaid at read time.
use crate::{
    cache::Cache,
    drive::{Item, Listing, split},
};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS directories (
            path TEXT PRIMARY KEY, checked INTEGER NOT NULL, listing BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS members (
            parent TEXT NOT NULL, name TEXT NOT NULL, id TEXT NOT NULL, folder INTEGER NOT NULL,
            PRIMARY KEY(parent,name)
        );
        CREATE INDEX IF NOT EXISTS member_id ON members(id);
        CREATE TABLE IF NOT EXISTS delta (singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            link TEXT NOT NULL, checked INTEGER NOT NULL);
    ",
    )?;
    Ok(())
}

impl Cache {
    /// Uploads can update a single member without advancing the directory
    /// timestamp. Compare the listing too before publishing a background pin.
    pub(crate) fn snapshot(&self, path: &str) -> Result<Option<(i64, Vec<u8>)>> {
        Ok(self
            .lookup
            .lock()
            .query_row(
                "SELECT checked,listing FROM directories WHERE path=?",
                [path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn directory(
        &self,
        path: &str,
        ttl: Duration,
    ) -> Result<Option<(Duration, Listing)>> {
        let row: Option<(i64, Vec<u8>)> = self
            .lookup
            .lock()
            .query_row(
                "SELECT max(checked,0),listing FROM directories WHERE path=? AND (checked>=0 OR (checked=-1 AND ?))",
                params![path,ttl==Duration::MAX],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((checked, bytes)) = row else {
            return Ok(None);
        };
        let Some(age) = UNIX_EPOCH
            .checked_add(Duration::from_millis(checked as u64))
            .and_then(|t| t.elapsed().ok())
            .filter(|age| *age < ttl)
        else {
            return Ok(None);
        };
        Ok(Some((age, serde_json::from_slice(&bytes)?)))
    }

    pub(crate) fn store_directory(&self, path: &str, entries: &Listing) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        Self::store_listing(&tx, path, entries)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn store_listing(tx: &Transaction<'_>, path: &str, entries: &Listing) -> Result<()> {
        let bytes = serde_json::to_vec(entries)?;
        crate::scope::reconcile_listing(tx, path, entries)?;
        tx.execute(
            "INSERT OR REPLACE INTO directories VALUES(?,?,?)",
            params![
                path,
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64,
                bytes
            ],
        )?;
        tx.execute("DELETE FROM members WHERE parent=?", [path])?;
        {
            let mut insert = tx.prepare("INSERT INTO members VALUES(?,?,?,?)")?;
            for (name, item) in entries {
                if let Some(v) = &item.version {
                    insert.execute(params![path, name, v.id, item.folder])?;
                }
            }
        }
        Ok(())
    }

    /// An individual successful write updates an existing snapshot. Never
    /// turn a partial view of an unvisited directory into a full listing.
    pub(crate) fn store_member(tx: &Transaction<'_>, path: &str, item: &Item) -> Result<()> {
        let (dir, name) = split(path);
        let v = item.version.as_ref().context("Missing member version")?;
        if let Some(bytes) = tx
            .query_row("SELECT listing FROM directories WHERE path=?", [dir], |r| {
                r.get::<_, Vec<u8>>(0)
            })
            .optional()?
        {
            let mut listing: Listing = serde_json::from_slice(&bytes)?;
            listing.insert(name.into(), item.clone());
            tx.execute(
                "UPDATE directories SET listing=? WHERE path=?",
                params![serde_json::to_vec(&listing)?, dir],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO members VALUES(?,?,?,?)",
                params![dir, name, v.id, item.folder],
            )?;
        }
        Ok(())
    }

    /// Invalidate before a remote mutation: a lost response can still mean success.
    pub(crate) fn invalidate(&self, path: &str) -> Result<()> {
        self.db.lock().execute(
            "UPDATE directories SET checked=-2 WHERE path=?1 OR path=?2 OR instr(path, ?2 || '/')=1",
            params![split(path).0,path])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{Drive, Local};

    #[test]
    fn listing_a_new_parent_rejects_snapshots_of_a_replaced_mount() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        std::fs::create_dir_all(drive.0.join("A"))?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        for path in ["/A", "/A/B", "/AB"] {
            cache.store_directory(path, &Listing::new())?;
        }
        cache.db.lock().execute_batch(
            "INSERT INTO folder_roots VALUES('/A','former-id'),('/A/B','child-id')",
        )?;
        cache.store_directory("/", &drive.list("/")?)?;
        for path in ["/A", "/A/B"] {
            assert!(cache.directory(path, Duration::MAX)?.is_none());
        }
        assert!(cache.directory("/AB", Duration::MAX)?.is_some());
        Ok(())
    }

    #[test]
    fn persistent_listings_expire_and_invalidate_by_component() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        std::fs::create_dir(&drive.0)?;
        std::fs::write(drive.0.join("file"), "hello")?;
        {
            let cache = Cache::open(&state, 0)?;
            cache.bind(&drive)?;
            cache.store_directory("/", &drive.list("/")?)?;
            for path in ["/dir_%/sub", "/dir_x/sub"] {
                cache.store_directory(path, &Listing::new())?;
            }
        }
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        assert_eq!(
            cache.directory("/", Duration::MAX)?.unwrap().1["file"].size,
            5
        );
        assert!(cache.directory("/", Duration::ZERO)?.is_none());
        cache.invalidate("/dir_%")?;
        assert!(cache.directory("/", Duration::MAX)?.is_none());
        assert!(cache.directory("/dir_%/sub", Duration::MAX)?.is_none());
        assert!(
            cache
                .directory("/dir_x/sub", Duration::MAX)?
                .unwrap()
                .1
                .is_empty()
        );
        Ok(())
    }
}
