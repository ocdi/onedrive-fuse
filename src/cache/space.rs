//! Manual eviction from a live mount. Automatic LRU eviction and the
//! unmounted CLI's cache clear have separate policies.
use super::Cache;
use crate::drive::{Item, Version};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use std::{collections::BTreeMap, fs, io};

impl Cache {
    pub(crate) fn local_only(&self, path: &str) -> Result<bool> {
        Ok(self.lookup.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM local_dirs WHERE path=?1 OR instr(?1,path||'/')=1)",
            [path],
            |r| r.get(0),
        )?)
    }

    /// Only visit the selected cache keys. Include dirty files so callers
    /// can report skips even when there is nothing safe to evict.
    pub(crate) fn space_candidates(
        &self,
        paths: &[String],
    ) -> Result<BTreeMap<String, Option<Version>>> {
        let db = self.lookup.lock();
        let mut query = db.prepare(
            "SELECT path,id,etag FROM files WHERE path=?1 OR (path>=?2 AND path<?3)
             UNION SELECT path,id,etag FROM ranges WHERE path=?1 OR (path>=?2 AND path<?3)
             UNION SELECT path,NULL,NULL FROM pending_moves WHERE path=?1 OR (path>=?2 AND path<?3)
             UNION SELECT path,NULL,NULL FROM pending_dirs WHERE path=?1 OR (path>=?2 AND path<?3)",
        )?;
        let mut result = BTreeMap::new();
        for path in paths {
            let base = path.trim_end_matches('/');
            for row in
                query.query_map(params![path, format!("{base}/"), format!("{base}0")], |r| {
                    let id: Option<String> = r.get(1)?;
                    let etag: Option<String> = r.get(2)?;
                    Ok((
                        r.get(0)?,
                        id.zip(etag).map(|(id, etag)| Version { id, etag }),
                    ))
                })?
            {
                // Mixed versions cannot prove which copy was selected.
                let (path, version) = row?;
                result
                    .entry(path)
                    .and_modify(|old| {
                        if *old != version {
                            *old = None;
                        }
                    })
                    .or_insert(version);
            }
        }
        Ok(result)
    }

    /// Called under the namespace and inode guards, *after* getting a fresh
    /// remote listing. Test every blob before unlinking any part of a file.
    pub(crate) fn free_verified(
        &self,
        path: &str,
        remote: &Item,
        previous: Option<&Item>,
    ) -> Result<u64> {
        self.relative(path)?;
        let v = remote.version.as_ref().context("Missing version")?;
        ensure!(
            !remote.folder && !v.id.is_empty() && !v.etag.is_empty(),
            "Unverified file"
        );
        let legacy = previous.is_some_and(|item| {
            !item.folder && item.version == remote.version && item.size == remote.size
        });
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let (parent, name) = crate::drive::split(path);
        let protected: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM pin_coverage p
                WHERE (p.path='/' OR p.path=?1 OR instr(?1,p.path||'/')=1)
                  AND (NOT p.replaced OR NOT EXISTS(
                    SELECT 1 FROM members m JOIN directories d ON d.path=m.parent
                    WHERE m.parent=?2 AND m.name=?3 AND m.id=?4 AND m.folder=0 AND d.checked>=0))
                UNION ALL SELECT 1 FROM local_dirs WHERE path=?1 OR instr(?1,path||'/')=1
                UNION ALL SELECT 1 FROM pending_dirs WHERE path=?1 OR instr(?1,path||'/')=1
                UNION ALL SELECT 1 FROM pending_moves WHERE path=?1 OR source=?1
                UNION ALL SELECT 1 FROM pending_deletes WHERE path=?1 OR instr(?1,path||'/')=1
                UNION ALL SELECT 1 FROM files WHERE path=?1 AND (state!='clean' OR pinned!=0))",
            params![path, parent, name, v.id],
            |r| r.get(0),
        )?;
        ensure!(!protected, "Protected file");
        let blobs = tx
            .prepare(
                "SELECT blob,size,id IS ?2 AND etag IS ?3 AND size=?4 FROM files WHERE path=?1
             UNION ALL SELECT blob,size,id=?2 AND etag=?3 AND start>=0 AND size<=?4-start
               AND coalesce(total=?4,?5) FROM ranges WHERE path=?1",
            )?
            .query_map(
                params![path, v.id, v.etag, i64::try_from(remote.size)?, legacy],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, bool>(2)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(!blobs.is_empty(), "Cache changed");
        let mut bytes = 0;
        for (blob, size, verified) in &blobs {
            let size = u64::try_from(*size)?;
            ensure!(
                *verified && self.blobs.join(blob).metadata()?.len() == size,
                "Version or size mismatch"
            );
            bytes += size;
        }
        tx.execute("DELETE FROM ranges WHERE path=?", [path])?;
        tx.execute("DELETE FROM files WHERE path=?", [path])?;
        tx.commit()?;
        drop(db);
        for (blob, _, _) in blobs {
            if let Err(err) = fs::remove_file(self.blobs.join(blob))
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(err.into());
            }
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache::Window,
        drive::{Drive, Local},
    };

    #[test]
    fn only_verified_replacement_copies_can_leave_a_pending_pin() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        let tree = drive.0.join("tree");
        fs::create_dir_all(&tree)?;
        fs::write(tree.join("old"), "saved")?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 1024)?;
        cache.bind(&drive)?;
        let root = drive.list("/")?;
        let target = &root["tree"].version.as_ref().unwrap().id;
        cache.store_directory("/", &root)?;
        let original = drive.list("/tree")?;
        cache.store_directory("/tree", &original)?;
        cache.acquire(&drive, "/tree/old", Some(&original["old"]), false, false)?;
        cache.release("/tree/old")?;
        {
            let db = cache.db.lock();
            db.execute("INSERT INTO pins VALUES('/tree',2)", [])?;
            db.execute("INSERT INTO pin_targets VALUES('/tree',?,1)", [target])?;
        }
        fs::rename(&tree, drive.0.join("original"))?;
        fs::create_dir(&tree)?;
        fs::write(tree.join("new"), "fresh")?;
        cache.store_directory("/", &drive.list("/")?)?;
        let replacement = drive.list("/tree")?;
        cache.store_directory("/tree", &replacement)?;
        let item = &replacement["new"];
        let path = "/tree/new";
        let read = || -> Result<()> {
            cache.acquire(&drive, path, Some(item), false, false)?;
            cache.release(path)
        };
        read()?;
        cache.invalidate("/tree")?;
        assert_eq!(cache.clear_clean()?, 0);
        assert!(cache.free_verified(path, item, None).is_err());
        cache.store_directory("/", &drive.list("/")?)?;
        assert_eq!(cache.clear_clean()?, 0); // child listing still invalid
        cache.store_directory("/tree", &replacement)?;
        cache
            .db
            .lock()
            .execute("INSERT INTO pins VALUES('/',1)", [])?;
        assert_eq!(cache.clear_clean()?, 0);
        assert!(cache.free_verified(path, item, None).is_err());
        cache.remove_pin("/")?;
        assert_eq!(cache.free_verified(path, item, None)?, 5);
        read()?;
        assert_eq!(cache.clear_clean()?, 1);
        read()?;
        // Reopen with the old path-only view to exercise the upgrade.
        cache.db.lock().execute_batch(
            "DROP VIEW disposable_files;
             DROP VIEW pin_coverage;
             DROP INDEX member_path;
             CREATE VIEW disposable_files AS SELECT * FROM files WHERE 0;",
        )?;
        drop(cache);
        let cache = Cache::open(&state, 0)?;
        cache.evict()?;
        let candidates = cache.space_candidates(&["/tree".into()])?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates["/tree/old"], original["old"].version);
        assert!(
            cache
                .db
                .lock()
                .prepare(
                    "SELECT 1 FROM pins JOIN pin_targets USING(path)
            WHERE path='/tree' AND complete=2 AND id=?"
                )?
                .exists([target])?
        );
        Ok(())
    }

    #[test]
    fn late_pin_download_cannot_replace_a_new_local_edit() -> Result<()> {
        use std::os::unix::fs::FileExt;
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("a"), b"original")?;
        let cache = Cache::open(&tmp.path().join("state"), 1024)?;
        cache.bind(&drive)?;
        let item = &drive.list("/")?["a"];
        let staged = cache.stage(&drive, "/a", Some(item), false)?;
        let writer = cache.acquire(&drive, "/a", Some(item), true, true)?;
        writer.write_all_at(b"new edit", 0)?;
        cache.enqueue("/a", &writer, None)?;
        cache.release("/a")?;
        assert!(cache.install("/a", Some(item), false, staged).is_err());
        let file = cache.queued("/a")?.unwrap();
        assert_eq!(fs::read(cache.blobs.join(file.blob))?, b"new edit");
        Ok(())
    }

    #[test]
    fn verification_rejects_mismatched_sizes_ids_and_edits_after_the_online_check() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("a"), b"data")?;
        let cache = Cache::open(&tmp.path().join("state"), 1024)?;
        cache.bind(&drive)?;
        let item = &drive.list("/")?["a"];
        cache.read_range(&drive, "/a", item, &mut Window::default(), 0, &mut [0])?;
        let free = |remote| cache.free_verified("/a", remote, None);
        let mut larger = item.clone();
        larger.size += 1;
        assert!(free(&larger).is_err());
        let mut other = item.clone();
        other.version.as_mut().unwrap().id.push('2');
        assert!(free(&other).is_err());
        cache
            .db
            .lock()
            .execute("UPDATE ranges SET total=NULL", [])?;
        assert!(free(item).is_err());
        assert!(cache.free_verified("/a", item, Some(&other)).is_err());
        assert_eq!(cache.free_verified("/a", item, Some(item))?, 4);

        cache.acquire(&drive, "/a", Some(item), false, false)?;
        assert!(free(item).is_err());
        cache.release("/a")?;
        assert!(free(&larger).is_err());
        assert!(free(&other).is_err());
        for state in [
            "editing",
            "queued",
            "locked",
            "pending",
            "conflict",
            "interrupted",
        ] {
            cache
                .db
                .lock()
                .execute("UPDATE files SET state=?", [state])?;
            assert!(free(item).is_err());
        }
        cache
            .db
            .lock()
            .execute_batch("UPDATE files SET state='clean'; INSERT INTO pins VALUES('/',0)")?;
        assert!(free(item).is_err());
        cache.remove_pin("/")?;
        assert_eq!(free(item)?, 4);
        assert_eq!(cache.blobs.read_dir()?.count(), 0);
        Ok(())
    }
}
