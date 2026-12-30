//! One change cursor per shortcut destination, independent of the drive
//! cursor. A delta is evidence to re-list, never a source of owner paths.
use super::{Drive, Entry, Shared, browse::Snapshot, error};
use crate::{cache::Cache, drive::Listing};
use anyhow::{Result, bail, ensure};
use rusqlite::{OptionalExtension, params};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) fn init(cache: &Cache) -> Result<()> {
    cache.db.lock().execute_batch(
        "CREATE TABLE IF NOT EXISTS shared_feeds(
            key TEXT PRIMARY KEY, cursor TEXT NOT NULL, generation INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS shared_listings(
            key TEXT NOT NULL, path TEXT NOT NULL, folder TEXT NOT NULL,
            checked INTEGER NOT NULL, listed INTEGER NOT NULL, listing BLOB NOT NULL,
            PRIMARY KEY(key,path));
         DELETE FROM shared_listings WHERE listed < unixepoch()-86400 OR checked > unixepoch();
         DELETE FROM shared_feeds WHERE key NOT IN (SELECT key FROM shared_listings);",
    )?;
    Ok(())
}

fn now() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64)
}

impl Entry {
    // The key already identifies the owner drive and target root. Require
    // an exact nested folder ID too, even when the path is unchanged.
    fn folder(&self) -> Option<&str> {
        if self.path == "/" {
            Some("")
        } else {
            self.item.version.as_ref().map(|v| v.id.as_str())
        }
    }
}

impl Snapshot {
    pub(super) fn restore(cache: &Cache, entry: &Entry) -> Result<Option<Self>> {
        let Some(id) = entry.folder() else {
            return Ok(None);
        };
        let row = cache.lookup.lock().query_row(
            "SELECT generation,checked,listed,listing FROM shared_listings JOIN shared_feeds USING(key)
             WHERE key=? AND path=? AND folder=?",
            params![entry.key, entry.path, id],
            |r| Ok((r.get(0)?, r.get::<_,i64>(1)?, r.get::<_,i64>(2)?,r.get::<_,Vec<u8>>(3)?)),
        ).optional()?;
        let Some((generation, checked, listed, bytes)) = row else {
            return Ok(None);
        };
        let wall = now()?;
        if !(wall - 86400..=wall).contains(&checked) || !(wall - 86400..=checked).contains(&listed)
        {
            return Ok(None);
        }
        let Ok(listing) = serde_json::from_slice(&bytes) else {
            return Ok(None);
        };
        let mut snapshot = Self::new(listing, 0);
        snapshot.generation = Some(generation);
        snapshot.checked = UNIX_EPOCH + Duration::from_secs(checked as u64);
        snapshot.listed = listed;
        snapshot.restored = true;
        Ok(Some(snapshot))
    }

    pub(super) fn stamp(&self) -> (Option<i64>, i64) {
        (self.generation, self.listed)
    }

    pub(super) fn persist(&self, shared: &Shared, cache: &Cache, entry: &Entry) -> Result<()> {
        let (Some(generation), Some(id)) = (self.generation, entry.folder()) else {
            shared.purge(&entry.key, Some(&entry.path));
            return Ok(());
        };
        let bytes = if self.renewed {
            None
        } else {
            Some(serde_json::to_vec(&self.listing)?)
        };
        let db = cache.db.lock();
        let reg = shared.registry.read();
        ensure!(
            reg.current(entry) && reg.revision(&entry.key) == self.revision,
            error(libc::ESTALE)
        );
        let checked = self.checked.duration_since(UNIX_EPOCH)?.as_secs() as i64;
        // A concurrent poll can advance the generation during a long listing.
        // Never bind that old response to the newer cursor.
        if let Some(bytes) = bytes {
            db.execute(
                "INSERT OR REPLACE INTO shared_listings
                 SELECT key,?1,?2,?3,?4,?5 FROM shared_feeds WHERE key=?6 AND generation=?7",
                params![
                    entry.path,
                    id,
                    checked,
                    self.listed,
                    bytes,
                    entry.key,
                    generation
                ],
            )?;
        } else {
            db.execute(
                "UPDATE shared_listings SET checked=? WHERE key=? AND path=? AND folder=?
                 AND EXISTS(SELECT 1 FROM shared_feeds WHERE key=? AND generation=?)",
                params![checked, entry.key, entry.path, id, entry.key, generation],
            )?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Feed {
    cursor: Option<String>,
    generation: i64,
    checked: Option<SystemTime>,
    retry: Option<Instant>,
    unsupported: bool,
}

pub(super) enum Update {
    Same(SystemTime),
    Listed(Listing, Option<i64>),
}

impl Update {
    pub(super) fn apply(self, previous: Option<Snapshot>, revision: u64) -> Snapshot {
        match self {
            Self::Same(checked) => {
                let mut snapshot = previous.expect("unchanged requires a prior listing");
                snapshot.checked = checked;
                snapshot.restored = false;
                snapshot.queued = false;
                snapshot.renewed = true;
                snapshot
            }
            Self::Listed(listing, generation) => {
                let mut snapshot = Snapshot::new(listing, revision);
                snapshot.generation = generation;
                snapshot
            }
        }
    }
}

impl Shared {
    pub(super) fn purge(&self, key: &str, path: Option<&str>) {
        let Some(cache) = self.cache.upgrade() else {
            return;
        };
        let db = cache.db.lock();
        if db
            .execute(
                "DELETE FROM shared_listings WHERE key=? AND (? IS NULL OR path=?)",
                params![key, path, path],
            )
            .is_err()
        {
            event!("could not discard shared listings");
        }
    }

    pub(super) fn check_listing(
        &self,
        drive: &dyn Drive,
        entry: &Entry,
        revision: u64,
        ttl: Duration,
        prior: Option<(Option<i64>, i64)>,
    ) -> Result<Update> {
        let cache = self.cache.upgrade().ok_or_else(|| error(libc::ESTALE))?;
        let slot = self
            .registry
            .write()
            .feeds
            .entry(entry.key.clone())
            .or_default()
            .clone();
        // Serialize cursor advances for this destination only. Browsing an
        // existing snapshot never takes this mutex.
        let mut feed = slot.lock();
        if feed.retry.is_some_and(|due| due > Instant::now()) {
            bail!(error(libc::EAGAIN));
        }
        if feed.cursor.is_none()
            && !feed.unsupported
            && let Some((cursor, generation)) = cache
                .lookup
                .lock()
                .query_row(
                    "SELECT cursor,generation FROM shared_feeds WHERE key=?",
                    [&entry.key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
        {
            feed.cursor = Some(cursor);
            feed.generation = generation;
        }
        let reusable = |feed: &Feed| {
            prior.is_some_and(|(generation, listed)| {
                generation == Some(feed.generation)
                    && feed.cursor.is_some()
                    && now().is_ok_and(|t| (t - 3600..=t).contains(&listed))
            })
        };
        let recent = feed
            .checked
            .filter(|t| t.elapsed().is_ok_and(|age| age < ttl));
        if let Some(checked) = recent
            && reusable(&feed)
        {
            return Ok(Update::Same(checked));
        }
        let link = self.verified(drive, entry)?;
        if !feed.unsupported && recent.is_none() {
            let delta = drive
                .shared_delta(&link, feed.cursor.as_deref())
                .inspect_err(|e| {
                    if let Some(delay) = e.downcast_ref::<crate::drive::RetryAfter>() {
                        feed.retry = Instant::now().checked_add(delay.0);
                    }
                    self.invalidate_access(&entry.key);
                })?;
            let mut db = cache.db.lock();
            let reg = self.registry.read();
            if !reg.current(entry) || reg.revision(&entry.key) != revision {
                bail!(error(libc::ESTALE));
            }
            let tx = db.transaction()?;
            let changed = feed.cursor.is_none() || delta.as_ref().is_none_or(|d| d.changed);
            if delta.as_ref().is_some_and(|d| d.changed) && feed.cursor.is_some() {
                self.read_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::Release);
            }
            let generation = feed.generation + i64::from(changed);
            if changed {
                tx.execute("DELETE FROM shared_listings WHERE key=?", [&entry.key])?;
            }
            if let Some(delta) = &delta {
                tx.execute(
                    "INSERT OR REPLACE INTO shared_feeds VALUES(?,?,?)",
                    params![entry.key, delta.cursor, generation],
                )?;
            } else {
                tx.execute("DELETE FROM shared_feeds WHERE key=?", [&entry.key])?;
            }
            tx.commit()?;
            feed.unsupported = delta.is_none();
            feed.cursor = delta.map(|d| d.cursor);
            feed.generation = generation;
            let checked = SystemTime::now();
            feed.checked = Some(checked);
            event!(
                "shared delta available={} changed={changed}",
                !feed.unsupported
            );
            if !changed && reusable(&feed) {
                return Ok(Update::Same(checked));
            }
        }
        let generation = feed.cursor.as_ref().map(|_| feed.generation);
        drop(feed);
        Ok(Update::Listed(
            self.fetch_children(drive, entry, &link)?,
            generation,
        ))
    }
}
