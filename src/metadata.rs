//! Remote-only directory snapshots. Local edits are overlaid at read time.
use crate::{
    cache::Cache,
    drive::{Item, Listing, Shortcuts, split},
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
        CREATE TABLE IF NOT EXISTS directory_links (
            path TEXT PRIMARY KEY, links BLOB NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS clear_directory_links AFTER INSERT ON directories
            BEGIN DELETE FROM directory_links WHERE path=NEW.path; END;
        CREATE TABLE IF NOT EXISTS delta (singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            link TEXT NOT NULL, checked INTEGER NOT NULL);
    ",
    )?;
    Ok(())
}

impl Cache {
    pub(crate) fn needs_refresh(&self, path: &str) -> Result<bool> {
        Ok(self
            .lookup
            .lock()
            .prepare_cached("SELECT 1 FROM directories WHERE path=? AND checked=-1")?
            .exists([path])?)
    }
    /// None for links means an ordinary (or legacy) scan skipped shortcuts.
    /// An empty map means the scan confirmed there weren't any.
    pub(crate) fn browse_snapshot(&self, path: &str) -> Result<Option<BrowseSnapshot>> {
        let row = self.lookup.lock().query_row(
            "SELECT checked,listing,links FROM directories LEFT JOIN directory_links USING(path)
             WHERE path=? AND checked>=-1", [path],
            |r| Ok((r.get::<_,i64>(0)?,r.get::<_,Vec<u8>>(1)?,r.get::<_,Option<Vec<u8>>>(2)?))
        ).optional()?;
        let Some((checked, bytes, links)) = row else {
            return Ok(None);
        };
        let age = u64::try_from(checked)
            .ok()
            .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)))
            .and_then(|when| when.elapsed().ok());
        Ok(Some(BrowseSnapshot {
            age,
            items: serde_json::from_slice(&bytes)?,
            links: links.map(|b| serde_json::from_slice(&b)).transpose()?,
        }))
    }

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
        self.store_browsed(path, entries, None).map(drop)
    }

    pub(crate) fn store_browsed(
        &self,
        path: &str,
        entries: &Listing,
        links: Option<&Shortcuts>,
    ) -> Result<Vec<String>> {
        self.store_verified_listing(path, entries, links, None)
    }

    /// A cold child has no row for a concurrent parent refresh to expire.
    /// Check its original identity under the same write transaction that
    /// installs the listing. If the parent changes later, it expires our row.
    pub(crate) fn store_verified_listing(
        &self,
        path: &str,
        entries: &Listing,
        links: Option<&Shortcuts>,
        expected_folder: Option<&str>,
    ) -> Result<Vec<String>> {
        let mut db = self.db.lock();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(id) = expected_folder {
            let (parent, name) = split(path);
            let current = tx
                .prepare_cached(
                    "SELECT 1 FROM members m JOIN directories d ON d.path=m.parent
                 WHERE m.parent=? AND m.name=? AND m.folder=1 AND m.id=? AND d.checked>=0",
                )?
                .exists(params![parent, name, id])?;
            if !current {
                return Err(crate::drive::error(libc::ESTALE));
            }
        }
        let mut reused = crate::cache::ReusedCopies::default();
        let detached = self.store_listing(&tx, path, entries, &mut reused)?;
        if let Some(links) = links {
            tx.execute(
                "INSERT INTO directory_links VALUES(?,?)",
                params![path, serde_json::to_vec(links)?],
            )?;
        }
        reused.commit(tx, self)?;
        Ok(detached)
    }

    pub(crate) fn store_listing(
        &self,
        tx: &Transaction<'_>,
        path: &str,
        entries: &Listing,
        reused: &mut crate::cache::ReusedCopies,
    ) -> Result<Vec<String>> {
        self.reuse_listing(tx, path, entries, reused)?;
        let bytes = serde_json::to_vec(entries)?;
        let detached = crate::scope::reconcile_listing(tx, path, entries)?;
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
        Ok(detached)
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

pub(crate) struct BrowseSnapshot {
    pub age: Option<Duration>,
    pub items: Listing,
    pub links: Option<Shortcuts>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{Drive, Local};

    #[test]
    fn shortcut_snapshot_is_private_to_the_matching_full_listing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        let links = Shortcuts::from([(
            "alias".into(),
            crate::drive::Shortcut {
                id: "alias-id".into(),
                drive: "drive-id".into(),
                folder: "folder-id".into(),
                owner: Some("private owner".into()),
                destination: "private destination".into(),
            },
        )]);
        cache.store_browsed("/", &Listing::new(), Some(&links))?;
        let restored = cache.browse_snapshot("/")?.unwrap().links.unwrap();
        assert_eq!(restored["alias"].id, "alias-id");
        assert_eq!(restored["alias"].owner, None);
        assert!(restored["alias"].destination.is_empty());
        cache.store_directory("/", &Listing::new())?;
        assert!(cache.browse_snapshot("/")?.unwrap().links.is_none());
        cache.invalidate("/child")?;
        assert!(cache.browse_snapshot("/")?.is_none());
        Ok(())
    }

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
