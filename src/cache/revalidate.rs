//! A metadata-only change can advance a clean copy without a download.
//! Never change the version on which an open writer or journal entry relies.
use super::*;
use crate::drive::FileHashes;
use std::os::unix::fs::OpenOptionsExt;

// The state lock gives this connection exclusive write access. Track all
// listing mutations (including invalidations) without a schema migration.
pub(super) fn track_listings(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TEMP TABLE listing_generation (value INTEGER NOT NULL);
                      INSERT INTO listing_generation VALUES (0);",
    )?;
    for op in ["INSERT", "UPDATE", "DELETE"] {
        db.execute_batch(&format!(
            "CREATE TEMP TRIGGER listing_{op} AFTER {op} ON main.directories
             BEGIN UPDATE listing_generation SET value=value+1; END;"
        ))?;
    }
    Ok(())
}

fn generation(db: &Connection) -> Result<i64> {
    Ok(db
        .prepare_cached("SELECT value FROM listing_generation")?
        .query_row([], |r| r.get(0))?)
}

pub(super) struct Snapshot {
    dir: String,
    generation: i64,
    items: Listing,
}

// The database lock stays held from the first guarded update through
// commit. Restore changed timestamps if the listing transaction rolls back.
#[derive(Default)]
pub(crate) struct ReusedCopies {
    versions: Vec<(String, Version)>,
    restore: Vec<(PathBuf, SystemTime)>,
}

fn open_blob(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

impl Drop for ReusedCopies {
    fn drop(&mut self) {
        for (path, time) in self.restore.iter().rev() {
            if open_blob(path).and_then(|f| f.set_modified(*time)).is_err() {
                event!("cached timestamp rollback failed");
            }
        }
    }
}

impl ReusedCopies {
    pub(crate) fn commit(mut self, tx: rusqlite::Transaction<'_>, cache: &Cache) -> Result<()> {
        tx.commit()?;
        self.restore.clear();
        if !self.versions.is_empty() {
            // A metadata refresh is not a read. Keep the original expiry.
            let mut recent = cache.recent_reads.lock();
            for (path, version) in self.versions.drain(..) {
                if let Some((_, old)) = recent.get_mut(&path) {
                    *old = version;
                }
            }
        }
        Ok(())
    }
}

impl Cache {
    // Keep just the last directory. Parse outside both SQLite locks, then
    // compare the generation again under the writer lock before publication.
    fn verification_generation(&self, dir: &str, name: &str, item: &Item) -> Result<Option<i64>> {
        let current = generation(&self.db.lock())?;
        {
            let memo = self.verification_listing.lock();
            if let Some(snapshot) = memo.as_ref()
                && snapshot.dir == dir
                && snapshot.generation == current
            {
                return Ok((snapshot.items.get(name) == Some(item)).then_some(current));
            }
        }
        let Some((checked, bytes)) = self.snapshot(dir)? else {
            return Ok(None);
        };
        if checked < 0 {
            return Ok(None);
        }
        let items: Listing = serde_json::from_slice(&bytes)?;
        let matches = items.get(name) == Some(item);
        *self.verification_listing.lock() = Some(Snapshot {
            dir: dir.to_owned(),
            generation: current,
            items,
        });
        Ok(matches.then_some(current))
    }

    // Called in the same transaction as the directory update. Only use a
    // prior content tag if that snapshot describes the exact cached version.
    pub(crate) fn reuse_listing(
        &self,
        db: &rusqlite::Transaction<'_>,
        dir: &str,
        items: &Listing,
        reused: &mut ReusedCopies,
    ) -> Result<()> {
        if !items
            .values()
            .any(|i| i.content.as_ref().is_some_and(|c| c.tag.is_some()))
        {
            return Ok(());
        }
        let mut rows = db.prepare_cached(
            "SELECT path,id,etag,size,blob FROM files WHERE parent=? AND state='clean' AND pinned=0
             AND id IS NOT NULL AND etag IS NOT NULL",
        )?;
        let candidates = rows
            .query_map([dir], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut previous = None;
        for (path, id, etag, size, blob) in candidates {
            let name = split(&path).1;
            let Some(item) = items.get(name) else {
                continue;
            };
            let (Some(new), Some(content)) = (&item.version, &item.content) else {
                continue;
            };
            if item.folder
                || id.is_empty()
                || id != new.id
                || etag == new.etag
                || u64::try_from(size).ok() != Some(item.size)
                || content.tag.is_none()
            {
                continue;
            }
            if previous.is_none() {
                let Some(bytes) = db
                    .query_row(
                        "SELECT listing FROM directories WHERE path=? AND checked>=-1",
                        [dir],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .optional()?
                else {
                    break;
                };
                // A damaged old snapshot must not block its replacement.
                previous = serde_json::from_slice::<Listing>(&bytes).ok();
                if previous.is_none() {
                    break;
                }
            }
            let Some(old) = previous.as_ref().and_then(|l| l.get(name)) else {
                continue;
            };
            if !old.folder
                && old.size == item.size
                && old
                    .version
                    .as_ref()
                    .is_some_and(|v| v.id == id && v.etag == etag)
                && old.content.as_ref() == Some(content)
                && self
                    .blobs
                    .join(blob)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == item.size)
            {
                self.advance_copy(db, &path, &etag, item, reused)?;
            }
        }
        Ok(())
    }

    fn advance_copy(
        &self,
        db: &rusqlite::Transaction<'_>,
        path: &str,
        old: &str,
        item: &Item,
        reused: &mut ReusedCopies,
    ) -> Result<bool> {
        let new = item.version.as_ref().context("Missing cached version")?;
        let Some(blob) = db
            .prepare_cached(
                "SELECT blob FROM files WHERE path=?1 AND id=?2 AND etag=?3 AND size=?4
             AND state='clean' AND pinned=0
             AND NOT EXISTS (SELECT 1 FROM pending_times WHERE path=?1)
             AND NOT EXISTS (SELECT 1 FROM pending_moves WHERE path=?1 OR source=?1)
             AND NOT EXISTS (SELECT 1 FROM pending_deletes WHERE path=?1)",
            )?
            .query_row(params![path, new.id, old, i64::try_from(item.size)?], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
        else {
            return Ok(false);
        };
        let local = self.blobs.join(blob);
        // An unusable blob must not prevent a directory refresh. Keep
        // its old version so the ordinary download path can replace it.
        let Ok(file) = open_blob(&local) else {
            return Ok(false);
        };
        let Ok(previous) = file.metadata().and_then(|m| m.modified()) else {
            return Ok(false);
        };
        if previous != item.modified {
            if file.set_modified(item.modified).is_err() {
                return Ok(false);
            }
            reused.restore.push((local, previous));
        }
        // The transaction and cache lock still protect the row checked above.
        db.prepare_cached("UPDATE files SET etag=? WHERE path=?")?
            .execute(params![new.etag, path])?;
        reused.versions.push((path.into(), new.clone()));
        event!("reused complete cached file after metadata change");
        Ok(true)
    }

    // Legacy snapshots and some delta cursors lack a content tag. Check
    // the local bytes outside SQLite locks, then recheck both revisions.
    pub(crate) fn verify_copy(
        &self,
        path: &str,
        item: &Item,
        check: impl Fn() -> Result<()>,
    ) -> Result<bool> {
        let (Some(new), Some(content)) = (&item.version, &item.content) else {
            return Ok(false);
        };
        // QuickXor alone is too weak to advance a writable base version.
        if item.folder || new.id.is_empty() || content.sha1.is_none() {
            return Ok(false);
        }
        let size = i64::try_from(item.size)?;
        let Some((blob, old)) = self
            .lookup
            .lock()
            .prepare_cached(
                "SELECT blob,etag FROM files WHERE path=? AND id=? AND etag!=? AND size=?
             AND state='clean' AND pinned=0",
            )?
            .query_row(params![path, new.id, new.etag, size], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        else {
            return Ok(false);
        };
        if self.mismatched_copies.lock().get(&blob) == Some(new) {
            return Ok(false);
        }
        let local = self.blobs.join(&blob);
        let mut file = open_blob(&local)?;
        let before = file.metadata()?;
        let hashes = FileHashes {
            sha1: content.sha1.clone(),
            quick_xor: content.quick_xor.clone(),
        };
        if !before.is_file() || before.len() != item.size {
            return Ok(false);
        }
        match hashes.verify_while(&mut file, item.size, || {
            check().map_err(|_| io::Error::from(io::ErrorKind::Interrupted).into())
        }) {
            Ok(true) => (),
            Ok(false) => return Ok(false),
            Err(err) if err.is::<io::Error>() => return Ok(false),
            Err(_) => {
                // A failed check can only suppress a future optimization.
                // Do not reread a large stale copy on every directory refresh.
                let mut misses = self.mismatched_copies.lock();
                if misses.len() >= 256 {
                    misses.clear();
                }
                misses.insert(blob, new.clone());
                return Ok(false);
            }
        }
        let (dir, name) = split(path);
        let Some(expected) = self.verification_generation(dir, name, item)? else {
            return Ok(false);
        };
        let mut db = self.db.lock();
        let stamp = |m: &fs::Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec(), m.len());
        if generation(&db)? != expected
            || stamp(&fs::symlink_metadata(local)?) != stamp(&before)
            || !db
                .prepare_cached("SELECT 1 FROM files WHERE path=? AND blob=?")?
                .exists(params![path, blob])?
        {
            return Ok(false);
        }
        let tx = db.transaction()?;
        let mut reused = ReusedCopies::default();
        let changed = self.advance_copy(&tx, path, &old, item, &mut reused)?;
        reused.commit(tx, self)?;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{FileContent, Listing, Local};
    use std::io::Read;

    fn fixture() -> Result<(tempfile::TempDir, Cache, Item)> {
        let tmp = tempfile::tempdir()?;
        let local = Local(tmp.path().join("remote"));
        fs::create_dir(&local.0)?;
        fs::write(local.0.join("video"), b"abc")?;
        let cache = Cache::open(&tmp.path().join("state"), 1024)?;
        cache.bind(&local)?;
        let mut item = local.list("/")?.remove("video").unwrap();
        cache.store_directory("/", &Listing::from([("video".into(), item.clone())]))?;
        cache.acquire(&local, "/video", Some(&item), false, false)?;
        cache.release("/video")?;
        item.version.as_mut().unwrap().etag = "updated".into();
        item.content = Some(Box::new(FileContent {
            sha1: Some("a9993e364706816aba3e25717850c26c9cd0d89d".into()),
            quick_xor: None,
            tag: None,
        }));
        Ok((tmp, cache, item))
    }

    #[test]
    fn checksum_reuses_legacy_copy_only_for_the_same_item_and_bytes() -> Result<()> {
        for case in [
            "match",
            "replaced",
            "size",
            "content",
            "missing",
            "inconsistent",
            "open",
            "queued",
            "stale",
        ] {
            let (_tmp, cache, mut item) = fixture()?;
            let prior = cache.cached_version("/video")?;
            match case {
                "replaced" => item.version.as_mut().unwrap().id.push('x'),
                "size" => item.size += 1,
                "content" => item.content.as_mut().unwrap().sha1 = Some("0".repeat(40)),
                "missing" => item.content = None,
                "inconsistent" => {
                    item.content.as_mut().unwrap().quick_xor =
                        Some("AAAAAAAAAAAAAAAAAAAAAAAAAAA=".into())
                }
                "open" | "queued" => {
                    let old = cache.browse_snapshot("/")?.unwrap().items;
                    let file = cache.cached("/video", Some(&old["video"]), true)?.unwrap();
                    if case == "queued" {
                        cache.start_edit("/video")?;
                        cache.enqueue("/video", &file, None)?;
                        cache.release("/video")?;
                    }
                }
                _ => (),
            }
            cache.store_directory("/", &Listing::from([("video".into(), item.clone())]))?;
            if case == "stale" {
                cache.invalidate("/video")?;
            }
            if case == "match" {
                assert!(cache.verify_copy("/video", &item, || Ok(()))?);
                let mut file = cache.cached("/video", Some(&item), false)?.unwrap();
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                assert_eq!(bytes, b"abc");
                assert_eq!(Some(cache.cached_version("/video")?), item.version);
            } else {
                assert!(!cache.verify_copy("/video", &item, || Ok(()))?, "{case}");
                assert_eq!(cache.cached_version("/video")?, prior, "{case}");
            }
        }
        Ok(())
    }

    #[test]
    fn changed_content_is_hashed_once_per_revision_and_never_by_cache_lookup() -> Result<()> {
        let (_tmp, cache, mut item) = fixture()?;
        item.content.as_mut().unwrap().sha1 = Some("0".repeat(40));
        let checks = std::cell::Cell::new(0);
        for revision in ["new", "newer"] {
            item.version.as_mut().unwrap().etag = revision.into();
            cache.store_directory("/", &Listing::from([("video".into(), item.clone())]))?;
            assert!(cache.cached("/video", Some(&item), true)?.is_none());
            for _ in 0..2 {
                assert!(!cache.verify_copy("/video", &item, || {
                    checks.set(checks.get() + 1);
                    Ok(())
                })?);
            }
        }
        assert_eq!(checks.get(), 2);
        Ok(())
    }

    #[test]
    fn verification_snapshot_tracks_invalidation_and_replacement() -> Result<()> {
        let (_tmp, cache, item) = fixture()?;
        let old = cache.browse_snapshot("/")?.unwrap().items;
        cache.store_directory("/", &Listing::from([("video".into(), item.clone())]))?;
        let first = cache.verification_generation("/", "video", &item)?.unwrap();
        assert_eq!(
            cache.verification_generation("/", "video", &item)?,
            Some(first)
        );
        cache.invalidate("/video")?;
        assert_eq!(cache.verification_generation("/", "video", &item)?, None);
        cache.store_directory("/", &old)?;
        assert_eq!(cache.verification_generation("/", "video", &item)?, None);
        assert_ne!(
            cache
                .verification_generation("/", "video", &old["video"])?
                .unwrap(),
            first
        );
        Ok(())
    }

    #[test]
    fn checksum_does_not_rebase_an_edit_or_a_newer_listing_during_verification() -> Result<()> {
        for edit in [true, false] {
            let (_tmp, cache, item) = fixture()?;
            let old = cache.browse_snapshot("/")?.unwrap().items;
            cache.store_directory("/", &Listing::from([("video".into(), item.clone())]))?;
            assert!(!cache.verify_copy("/video", &item, || {
                if edit {
                    let file = cache.cached("/video", Some(&old["video"]), true)?.unwrap();
                    cache.start_edit("/video")?;
                    cache.enqueue("/video", &file, None)?;
                    cache.release("/video")?;
                } else {
                    cache.store_directory("/", &old)?;
                }
                Ok(())
            })?);
            assert_eq!(Some(cache.cached_version("/video")?), old["video"].version);
            assert_eq!(cache.pending()?.len(), usize::from(edit));
        }
        Ok(())
    }
}
