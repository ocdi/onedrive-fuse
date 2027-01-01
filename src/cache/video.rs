//! Stage a complete video before the first read. Preserve previously
//! verified data until the replacement has been published atomically.
use super::*;
use crate::setup_protocol::VideoDownloads;
use std::io::Read;

impl clap::ValueEnum for VideoDownloads {
    fn value_variants<'a>() -> &'a [Self] {
        &[Self::Conservative, Self::Balanced, Self::Aggressive]
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.as_str()))
    }
}

pub(crate) enum Request<'a> {
    Full(&'a mut File),
    Gap(u64, &'a mut [u8]),
}

#[cfg(test)]
#[test]
fn video_reuses_matching_ranges_and_never_publishes_a_short_download() -> Result<()> {
    let root = tempfile::tempdir()?;
    let drive = crate::drive::Local(root.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let data: Vec<_> = (0..1_200_000).map(|i| (i % 251) as u8).collect();
    fs::write(drive.0.join("clip.mp4"), &data)?;
    let cache = Cache::open(&root.path().join("cache"), 2 << 20)?;
    cache.bind(&drive)?;
    let item = &drive.list("/")?["clip.mp4"];
    let key = "/clip.mp4";
    let mut window = Window::default();
    for pos in [0, item.size - 1] {
        cache.read_range(&drive, key, item, &mut window, pos, &mut [0; 8])?;
    }
    let (mut tmp, retrieved) = cache
        .stage_video(key, item, &|| Ok(()), |req| {
            let Request::Gap(offset, buf) = req else {
                panic!("repeated the whole download")
            };
            assert_eq!(offset, HEADER);
            assert_eq!(offset + buf.len() as u64, 4 * BLOCK);
            drive.read_range(key, item, offset, buf)
        })?
        .unwrap();
    assert_eq!(retrieved, 4 * BLOCK - HEADER);
    let mut bytes = vec![0; data.len()];
    tmp.as_file_mut().read_exact_at(&mut bytes, 0)?;
    assert_eq!(bytes, data);
    assert!(
        cache
            .stage_video("/new.mp4", item, &|| Ok(()), |req| {
                let Request::Full(file) = req else {
                    unreachable!()
                };
                file.write_all(b"short")?;
                Ok(())
            })
            .is_err()
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn reopening_recovers_interrupted_video_staging_and_deferred_unlinks() -> Result<()> {
    let root = tempfile::tempdir()?;
    let drive = crate::drive::Local(root.path().join("remote"));
    fs::create_dir(&drive.0)?;
    fs::write(drive.0.join("clip.mp4"), b"video")?;
    let item = &drive.list("/")?["clip.mp4"];
    let dir = root.path().join("cache");
    let cache = Cache::open(&dir, 2 << 20)?;
    cache.bind(&drive)?;
    let key = "/clip.mp4";
    let stage = || -> Result<NamedTempFile> {
        Ok(cache
            .stage_video(key, item, &|| Ok(()), |req| {
                let Request::Full(file) = req else {
                    unreachable!()
                };
                file.write_all(b"video")?;
                Ok(())
            })?
            .unwrap()
            .0)
    };
    let (_, abandoned) = stage()?.keep()?;
    let tmp = stage()?;
    let committed = tmp.path().to_owned();
    cache.read_range(&drive, key, item, &mut Window::default(), 0, &mut [0; 1])?;
    let old: String =
        cache
            .db
            .lock()
            .query_row("SELECT blob FROM ranges WHERE path=?", [key], |r| r.get(0))?;
    let path = cache.blobs.join(&old);
    // Make unlink fail, then restore the old extent to simulate a crash
    // between committing the replacement and removing its predecessor.
    let saved = root.path().join("saved");
    fs::rename(&path, &saved)?;
    cache.install_shared_video(key, key, item, tmp, item.size)?;
    assert!(
        cache
            .db
            .lock()
            .prepare("SELECT 1 FROM evicted_blobs WHERE blob=?")?
            .exists([old])?
    );
    fs::rename(saved, &path)?;
    drop(cache);
    let _reopened = Cache::open(&dir, 2 << 20)?;
    assert!(!abandoned.exists());
    assert!(!path.exists());
    assert_eq!(fs::read(committed)?, b"video");
    Ok(())
}

impl Cache {
    pub fn with_video_downloads(mut self, mode: VideoDownloads) -> Self {
        self.video_downloads = mode;
        self
    }

    pub(crate) fn video(&self, path: &str, item: &Item) -> bool {
        item.size > 0
            && item.size <= self.limit
            && path.rsplit_once('.').is_some_and(|(_, ext)| {
                [
                    "mp4", "m4v", "mov", "mts", "m2ts", "mkv", "avi", "webm", "mpeg", "mpg", "wmv",
                    "3gp", "flv", "vob",
                ]
                .iter()
                .any(|v| ext.eq_ignore_ascii_case(v))
            })
    }

    pub(crate) fn stage_video(
        &self,
        key: &str,
        item: &Item,
        wanted: &dyn Fn() -> Result<()>,
        mut fetch: impl FnMut(Request<'_>) -> Result<()>,
    ) -> Result<Option<(NamedTempFile, u64)>> {
        let version = item.version.as_ref().context("Missing video version")?;
        let ranges = {
            let db = self.db.lock();
            let mut stmt = db.prepare("SELECT start,size,blob FROM ranges WHERE path=? AND id=? AND etag=? ORDER BY start")?;
            stmt.query_map(params![key, version.id, version.etag], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut cached = Vec::new();
        let mut covered = 0;
        for (start, len, blob) in ranges {
            let (start, len) = (u64::try_from(start)?, u64::try_from(len)?);
            ensure!(
                crate::drive::valid_name(&blob)
                    && len > 0
                    && start <= item.size
                    && len <= item.size - start,
                "Invalid video range"
            );
            let path = self.blobs.join(blob);
            if path.metadata().is_ok_and(|m| m.len() == len) {
                if start == covered {
                    covered += len;
                }
                cached.push((start, len, path));
            }
        }
        if covered == item.size {
            return Ok(None);
        }
        wanted()?;
        let mut tmp = tempfile::Builder::new()
            .prefix(REVISION_PREFIX)
            .tempfile_in(&self.blobs)?;
        let _space = self.reserve_with_reclaim(item.size, false, Some(tmp.as_file()), false)?;
        let mut retrieved = 0;
        if cached.is_empty() {
            fetch(Request::Full(tmp.as_file_mut()))?;
            retrieved = item.size;
        } else {
            let mut pos = 0;
            let mut buf = vec![0; MAX_READ_AHEAD as usize];
            for (start, len, path) in cached.into_iter().chain([(item.size, 0, PathBuf::new())]) {
                while pos < start {
                    wanted()?;
                    let n = (start - pos).min(MAX_READ_AHEAD) as usize;
                    fetch(Request::Gap(pos, &mut buf[..n]))?;
                    tmp.write_all(&buf[..n])?;
                    pos += n as u64;
                    retrieved += n as u64;
                }
                if len == 0 || start < pos {
                    continue;
                }
                // Eviction can race staging. A vanished extent becomes part
                // of the next gap, without restarting the download.
                let mut file = match File::open(path) {
                    Ok(file) => file,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                };
                while pos < start + len {
                    wanted()?;
                    let n = (start + len - pos).min(MAX_READ_AHEAD) as usize;
                    file.read_exact(&mut buf[..n])?;
                    tmp.write_all(&buf[..n])?;
                    pos += n as u64;
                }
            }
        }
        wanted()?;
        ensure!(
            tmp.as_file().metadata()?.len() == item.size,
            "Incomplete video"
        );
        tmp.as_file().set_modified(item.modified)?;
        tmp.as_file().sync_all()?;
        File::open(&self.blobs)?.sync_all()?;
        activity::MISSES.fetch_add(1, Relaxed);
        Ok(Some((tmp, retrieved)))
    }

    // Keep owner content in the separate shared range namespace. This
    // lets remounts use the same permission checks and LRU as other ranges.
    pub(crate) fn install_shared_video(
        &self,
        key: &str,
        path: &str,
        item: &Item,
        tmp: NamedTempFile,
        retrieved: u64,
    ) -> Result<()> {
        let version = item.version.as_ref().context("Missing video version")?;
        let name = tmp.path().file_name().unwrap().to_str().unwrap();
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let old = tx
            .prepare("DELETE FROM ranges WHERE path=? RETURNING blob")?
            .query_map([key], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for blob in &old {
            Self::record_superseded(&tx, blob)?;
        }
        tx.execute("INSERT INTO ranges(path,id,etag,start,size,blob,touched,total) VALUES (?1,?2,?3,0,?4,?5,?6,?4)",
            params![key,version.id,version.etag,i64::try_from(item.size)?,name,now()])?;
        tx.commit()?;
        tmp.keep()?;
        DownloadEvent::new(path, item, item.size, retrieved).record(self, &db);
        drop(db);
        self.cleanup_superseded_batch(old);
        self.evict()
    }
}
