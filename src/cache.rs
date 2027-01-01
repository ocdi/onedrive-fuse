use crate::activity;
use crate::drive::{Drive, Item, Listing, Version, error, split};
use crate::logging::foreground::{TimedMutex, measure};
use crate::scope;
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize},
};
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::{NamedTempFile, TempPath};

mod capacity;
mod creation;
mod timestamps;
pub(crate) mod video;

pub(crate) enum Admission {
    /// Internal mutation, e.g. preserving a reader during replacement.
    Save,
    WritableOpen,
    Download,
    SpareSpace,
}

#[derive(Default)]
pub(crate) struct RangeReaders(Mutex<HashMap<String, usize>>);

pub(crate) struct RangeReader(Arc<RangeReaders>, String);

impl Drop for RangeReader {
    fn drop(&mut self) {
        let mut readers = self.0.0.lock();
        if let Some(count) = readers.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                readers.remove(&self.1);
            }
        }
    }
}

impl RangeReaders {
    pub(crate) fn watch(self: &Arc<Self>, id: &str) -> RangeReader {
        *self.0.lock().entry(id.to_owned()).or_default() += 1;
        RangeReader(self.clone(), id.to_owned())
    }

    pub(crate) fn active(&self) -> bool {
        !self.0.lock().is_empty()
    }
}
mod history;
pub(crate) use capacity::{DiscardUpdate, DownloadLimit};
pub(crate) use history::{DownloadEvent, DownloadSender};
mod inventory;
mod revalidate;
pub(crate) use revalidate::ReusedCopies;
pub(crate) type RecentReads =
    Arc<Mutex<std::collections::BTreeMap<String, (std::time::Instant, Version)>>>;
mod space;
mod verify;
pub use verify::VerificationReport;

const BLOCK: u64 = 256 * 1024;
const SMALL_FILE: u64 = 2 * BLOCK;
const HEADER: u64 = 16 * 1024;
const MAX_READ_AHEAD: u64 = 4 * 1024 * 1024;
// Older clients unconditionally delete .working- files on startup.
const REVISION_PREFIX: &str = ".revision-";

/// Match tempfile::Builder's six random ASCII letters or digits. A prefix
/// alone does not establish that an untracked file belongs to the cache.
pub fn temporary_revision(name: &str) -> bool {
    name.strip_prefix(REVISION_PREFIX)
        .or_else(|| name.strip_prefix(".working-"))
        .is_some_and(|suffix| {
            suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// The current range stays readable via its open descriptor even after LRU
/// eviction. A seek starts small again so previews don't pull in large gaps.
#[derive(Default)]
pub struct Window {
    current: Option<Extent>,
    pub(crate) download: DownloadCoverage,
}

/// Track application reads separately from coverage including read-ahead.
#[derive(Default)]
pub(crate) struct DownloadCoverage {
    retrieved: u64,
    last_event: Option<DownloadEvent>,
    read: Ranges,
    covered: Ranges,
    recorded: bool,
}

#[derive(Default)]
pub(crate) struct Ranges {
    read_through: u64,
    ahead: Vec<std::ops::Range<u64>>,
}

impl DownloadCoverage {
    // Count successful response payloads, including read-ahead and any
    // repeated ranges. Cache hits don't contribute network bytes.
    pub(crate) fn retrieved(&mut self, offset: u64, bytes: usize) {
        if self.recorded {
            return;
        }
        self.covered.insert(offset, bytes);
        self.retrieved = self.retrieved.saturating_add(bytes as u64);
    }

    fn read_bytes(&self) -> u64 {
        self.read.read_through
            + self
                .read
                .ahead
                .iter()
                .map(|range| range.end - range.start)
                .sum::<u64>()
    }

    pub(crate) fn finish(&mut self, history: &DownloadSender) {
        if let Some(mut event) = self.last_event.take() {
            let read = self.read_bytes();
            if event.full || event.read != read || event.retrieved != self.retrieved {
                event.read = read;
                event.retrieved = self.retrieved;
                event.at = now() / 1_000_000_000;
                let _ = history.try_send(event);
            }
        }
    }

    pub(crate) fn partial(&self, offset: u64) -> bool {
        offset > self.read.read_through
    }

    // Cached bytes can fill gaps between freshly downloaded ranges.
    pub(crate) fn delivered(&mut self, offset: u64, count: usize) {
        if !self.recorded {
            self.read.insert(offset, count);
            self.covered.insert(offset, count);
        }
    }
}

impl Ranges {
    pub(crate) fn complete(&self, size: u64) -> bool {
        size > 0 && self.read_through == size
    }

    pub(crate) fn insert(&mut self, offset: u64, count: usize) {
        if count == 0 {
            return;
        }
        let end = offset + count as u64;
        if offset <= self.read_through {
            self.read_through = self.read_through.max(end);
            while self
                .ahead
                .first()
                .is_some_and(|r| r.start <= self.read_through)
            {
                self.read_through = self.read_through.max(self.ahead.remove(0).end);
            }
        } else {
            // Parallel readers can deliver the tail before the middle. Keep
            // disjoint runs, bounding memory for sparse random-access reads.
            let first = self.ahead.partition_point(|r| r.end < offset);
            let last = self.ahead.partition_point(|r| r.start <= end);
            if first < last {
                let merged = offset.min(self.ahead[first].start)..end.max(self.ahead[last - 1].end);
                self.ahead.splice(first..last, [merged]);
            } else if self.ahead.len() < 4096 {
                self.ahead.insert(first, offset..end);
            }
        }
    }
}

impl DownloadCoverage {
    pub(crate) fn report(&mut self, path: &str, item: &Item, history: &DownloadSender) {
        if self.recorded
            || item.size == 0
            || (self.read.read_through == 0 && self.read.ahead.is_empty())
        {
            return;
        }
        let full = self.covered.read_through == item.size || self.read.read_through == item.size;
        if !full
            && (self.retrieved == 0
                || self
                    .last_event
                    .as_ref()
                    .is_some_and(|last| last.at == now() / 1_000_000_000))
        {
            return;
        }
        let read = self.read_bytes();
        if !full
            && self
                .last_event
                .as_ref()
                .is_some_and(|last| last.read == read && last.retrieved == self.retrieved)
        {
            return;
        }
        let mut event = DownloadEvent::new(path, item, read, self.retrieved);
        event.full = full;
        let partial = (!full).then(|| event.clone());
        match history.try_send(event) {
            Ok(()) => {
                self.recorded = full;
                self.last_event = partial;
            }
            // Retry on close without letting a stale partial replace the completion.
            Err(std::sync::mpsc::TrySendError::Full(event)) if full => {
                self.last_event = Some(event);
            }
            Err(_) => {}
        }
    }
}

impl Window {
    pub(crate) fn read_cached(
        &mut self,
        offset: u64,
        len: usize,
        size: u64,
    ) -> Result<Option<Vec<u8>>> {
        let len = size.saturating_sub(offset).min(len as u64);
        if len == 0 {
            return Ok(Some(Vec::new()));
        }
        let Some(e) = self
            .current
            .as_ref()
            .filter(|e| offset >= e.start && offset + len <= e.end())
        else {
            return Ok(None);
        };
        let mut buf = vec![0; len as usize];
        e.read(&mut buf, offset - e.start)?;
        self.download.delivered(offset, buf.len());
        Ok(Some(buf))
    }

    /// Plan one miss. The cache will trim both ends to the actual gap.
    fn plan(&self, offset: u64, requested: u64, size: u64, limit: u64) -> std::ops::Range<u64> {
        // A PDF preview and a type probe can both start with 16 KiB.
        // For small files avoid a second round trip to read the trailer.
        if offset == 0 {
            if size < SMALL_FILE && (limit == 0 || size <= limit) {
                return 0..size;
            }
            if requested <= HEADER {
                return 0..HEADER.min(size);
            }
        }
        let (start, span) = match &self.current {
            // Catch up to the normal second window (256 + 512 KiB) if
            // the reader continues past a short header.
            Some(e) if e.end() == offset && offset == HEADER => (offset, 3 * BLOCK - HEADER),
            Some(e) if e.end() == offset => (offset, 2 * e.size.max(BLOCK)),
            _ => (offset / BLOCK * BLOCK, BLOCK),
        };
        // Cover a request straddling a block boundary in one trip. Once
        // streaming, include a short final tail instead of another GET.
        let wanted = span.max(offset - start + requested).min(MAX_READ_AHEAD);
        let remaining = size - start;
        if span > BLOCK && remaining <= wanted + BLOCK && remaining <= MAX_READ_AHEAD {
            return start..size;
        }
        start..start + wanted.min(remaining)
    }
}

struct Extent {
    start: u64,
    size: u64,
    data: RangeData,
}

enum RangeData {
    Disk(File),
    Memory(Preview),
}

// Bound retained windows across all inodes. Excess windows serve the
// current read only; the read worker pool bounds those transient buffers.
struct Preview {
    bytes: Vec<u8>,
    budget: Option<Arc<AtomicUsize>>,
}

impl Drop for Preview {
    fn drop(&mut self) {
        if let Some(budget) = &self.budget {
            budget.fetch_sub(self.bytes.capacity(), Relaxed);
        }
    }
}

impl Extent {
    fn read(&self, out: &mut [u8], offset: u64) -> io::Result<()> {
        match &self.data {
            RangeData::Disk(file) => file.read_exact_at(out, offset),
            RangeData::Memory(preview) => {
                out.copy_from_slice(&preview.bytes[offset as usize..offset as usize + out.len()]);
                Ok(())
            }
        }
    }
    fn end(&self) -> u64 {
        self.start + self.size
    }
}

pub struct Entry {
    pub path: String,
    pub blob: String,
    pub state: String,
    pub(crate) version: Option<Version>,
}

pub struct Status {
    pub times: Vec<(String, String)>,
    pub files: Vec<Entry>,
    pub folders: Vec<(String, String)>,
    pub moves: Vec<crate::moves::PendingMove>,
    pub deletes: Vec<crate::deletes::PendingDelete>,
    pub delete_notices: Vec<(String, &'static str)>,
}

impl Entry {
    pub fn queued(&self) -> bool {
        matches!(self.state.as_str(), "queued" | "locked")
    }

    fn row(row: &Row) -> rusqlite::Result<Self> {
        let version = match row.get("id")? {
            Some(id) => Some(Version {
                id,
                etag: row.get("etag")?,
            }),
            None => None,
        };
        Ok(Self {
            path: row.get("path")?,
            blob: row.get("blob")?,
            state: row.get("state")?,
            version,
        })
    }
}

/// One caller per path at a time (enforced by the inode lock). The DB lock
/// serializes pinning against eviction, and never spans a network request.
pub struct Cache {
    pub(crate) use_listing_ids: bool,
    // Zero-TTL mounts must never bind new edits to a previous mount's
    // listing. Keep only folder identities observed by this mount.
    fresh_folders:
        Mutex<std::collections::BTreeMap<String, std::collections::HashMap<String, String>>>,
    pub(crate) pin_progress: Mutex<Option<activity::PinProgress>>,
    pub(crate) live: activity::Live,
    preview_bytes: Arc<AtomicUsize>,
    pub(crate) deferred_space: Mutex<std::collections::HashSet<String>>,
    pub(crate) downloads: std::sync::Arc<crate::badges::Downloads>,
    pub(crate) pin_publish: Mutex<()>,
    pub(crate) recent_reads: RecentReads,
    mismatched_copies: Mutex<HashMap<String, Version>>,
    verification_listing: Mutex<Option<revalidate::Snapshot>>,
    pub(crate) staged_updates: Arc<AtomicU64>,
    pub(crate) range_readers: Arc<RangeReaders>,
    pub(crate) scope: std::sync::OnceLock<String>,
    pub(crate) profile_path: Option<PathBuf>,
    active_times: Mutex<HashMap<String, timestamps::ActiveTime>>,
    buffered_times: Mutex<HashMap<String, timestamps::Timestamp>>,
    creations: Mutex<creation::Pool>,
    saves: Mutex<Vec<creation::Save>>,
    time_writes: Mutex<Vec<timestamps::TimeWrite>>,
    pub(crate) db: TimedMutex<Connection>,
    pub(crate) lookup: TimedMutex<Connection>,
    // Only for transient handle pins, LRU touches and display history.
    // Take db first so these updates cannot race journal changes or eviction.
    bookkeeping: TimedMutex<Connection>,
    pub(crate) blobs: PathBuf,
    pub(crate) limit: u64,
    pub(crate) video_downloads: crate::setup_protocol::VideoDownloads,
    capacity: capacity::Capacity,
    // Fields drop in declaration order. Keep exclusive ownership through
    // all SQLite closes and any final WAL checkpoint.
    _lock: File,
    lifecycle: File,
}

impl Drop for Cache {
    fn drop(&mut self) {
        // Wait only for active verification snapshots, never network or hashing.
        // The directory descriptor closes after both SQLite connections.
        if self.lifecycle.lock().is_err() {
            event!("cache shutdown lock failed");
        }
        let _ = self.flush_buffered_times();
        let _ = self.flush_times();
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

impl Cache {
    pub fn open(root: &Path, limit: u64) -> Result<Self> {
        Self::open_checked(root, limit, true, || Ok(()))
    }

    pub fn try_open_for_diagnostics(root: &Path, limit: u64) -> Result<Self> {
        Self::open_checked(root, limit, false, || Ok(()))
    }

    /// SQLite application ID reserved for empty removal journals ("ODFR").
    pub const REMOVAL_ID: i32 = i32::from_be_bytes(*b"ODFR");

    /// Called only while holding the lifecycle and cache locks. Restore
    /// an index staged by a removal interrupted before final cleanup.
    pub fn recover_removal(root: &Path) -> Result<PathBuf> {
        let path = root.join("index.sqlite");
        let staged = root.join("removing.sqlite");
        match staged.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            meta => {
                let meta = meta?;
                ensure!(
                    meta.is_file()
                        && meta.nlink() == 1
                        && matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound),
                    "Ambiguous profile removal state"
                );
                // Inspect the SQLite header without opening an unrelated
                // database or touching any of its journal sidecars.
                let mut header = [0; 72];
                File::open(&staged)?.read_exact_at(&mut header, 0)?;
                ensure!(
                    &header[..16] == b"SQLite format 3\0"
                        && header[68..72] == Self::REMOVAL_ID.to_be_bytes(),
                    "Unexpected file in the profile state directory. Check removing.sqlite before retrying."
                );
                fs::rename(staged, &path)?;
                File::open(root)?.sync_all()?;
            }
        }
        Ok(path)
    }

    /// Revalidate saved settings after waiting for lifecycle operations and
    /// before creating a journal that would make a removed profile reappear.
    pub fn open_checked(
        root: &Path,
        limit: u64,
        wait: bool,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        let m = root.metadata()?;
        ensure!(
            m.uid() == unsafe { libc::getuid() } && m.mode() & 0o077 == 0,
            "State directory must be private (mode 0700)"
        );
        let lock = File::options()
            .create(true)
            .append(true)
            .open(root.join("lock"))?;
        let lifecycle = File::open(root)?;
        if wait {
            lifecycle.lock()?;
        } else {
            lifecycle.try_lock().inspect_err(|err| {
                if matches!(err, std::fs::TryLockError::WouldBlock) {
                    eprintln!("Cache startup, shutdown or verification in progress. Recovery skipped; editing entries may be interrupted saves. Check again when activity settles.");
                }
            })?;
        }
        lock.try_lock().context("State directory already in use")?;
        // An archive may have moved both descriptors while we waited.
        for (held, path) in [(&lifecycle, root.to_owned()), (&lock, root.join("lock"))] {
            let current = path.metadata().context("Profile moved during startup")?;
            let held = held.metadata()?;
            ensure!(
                (held.dev(), held.ino()) == (current.dev(), current.ino()),
                "Profile changed during startup. Retry the command."
            );
        }
        if root.parent().is_some_and(|dir| dir.ends_with("profiles"))
            && let Some(name) = root.file_name().and_then(|n| n.to_str())
        {
            ensure!(
                !root
                    .with_file_name(format!(".archived-{name}"))
                    .try_exists()?,
                "Profile was archived."
            );
        }
        check()?;
        let blobs = root.join("files");
        fs::create_dir_all(&blobs)?;
        // A live index takes precedence. Only removal needs to check for
        // staging-name collisions while a regular journal exists.
        let path = root.join("index.sqlite");
        if !path.try_exists()? {
            Self::recover_removal(root)?;
        }
        let db = Connection::open(&path)?;
        // Directory monitors probe unrelated names while an editor fsyncs.
        // Let those lookups read the last committed state during a save.
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        history::detach(&db)?;
        crate::metadata::init(&db)?;
        scope::init(&db)?;
        crate::folders::init(&db)?;
        crate::moves::init(&db)?;
        crate::deletes::init(&db)?;
        event!("cache opened limit_bytes={limit}");
        db.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS pending_times(path TEXT PRIMARY KEY, job BLOB NOT NULL, state TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS drive (identity TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS files (
                path TEXT PRIMARY KEY, parent TEXT NOT NULL, blob TEXT UNIQUE NOT NULL,
                id TEXT, etag TEXT, size INTEGER NOT NULL, touched INTEGER NOT NULL,
                state TEXT NOT NULL, pinned INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS by_parent ON files(parent,state);
            CREATE TABLE IF NOT EXISTS creation_parents(path TEXT PRIMARY KEY,id TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS upload_parent_conflicts(path TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS locked_content(
                path TEXT PRIMARY KEY, id TEXT NOT NULL, etag TEXT NOT NULL,
                ctag TEXT NOT NULL, size INTEGER NOT NULL
            );
            CREATE TRIGGER IF NOT EXISTS clear_locked_content AFTER UPDATE OF state,path,id,etag ON files
                WHEN old.state IN ('locked','pending') AND
                    (new.state NOT IN ('locked','pending') OR old.path!=new.path
                     OR old.id IS NOT new.id OR old.etag IS NOT new.etag)
                BEGIN DELETE FROM locked_content WHERE path=old.path; END;
            CREATE TRIGGER IF NOT EXISTS delete_locked_content AFTER DELETE ON files
                WHEN old.state IN ('locked','pending')
                BEGIN DELETE FROM locked_content WHERE path=old.path; END;
            CREATE TRIGGER IF NOT EXISTS clear_parent_conflict AFTER DELETE ON files WHEN old.state='conflict'
                BEGIN DELETE FROM upload_parent_conflicts WHERE path=old.path; END;
            CREATE TRIGGER IF NOT EXISTS resolve_parent_conflict AFTER UPDATE OF state,path,blob ON files WHEN old.state='conflict'
                BEGIN DELETE FROM upload_parent_conflicts WHERE path=old.path; END;
            CREATE TRIGGER IF NOT EXISTS clear_creation_parent AFTER DELETE ON files
                BEGIN DELETE FROM creation_parents WHERE path=old.path; END;
            CREATE TRIGGER IF NOT EXISTS finish_creation AFTER UPDATE OF id ON files WHEN new.id IS NOT NULL
                BEGIN DELETE FROM creation_parents WHERE path=old.path; END;
            CREATE INDEX IF NOT EXISTS unsynced_paths ON files(path) WHERE state!='clean';
            CREATE INDEX IF NOT EXISTS by_age ON files(touched) WHERE state='clean' AND pinned=0;
            CREATE TABLE IF NOT EXISTS ranges (
                path TEXT NOT NULL, id TEXT NOT NULL, etag TEXT NOT NULL,
                start INTEGER NOT NULL, size INTEGER NOT NULL, blob TEXT UNIQUE NOT NULL,
                touched INTEGER NOT NULL, PRIMARY KEY(path, start)
            );
            CREATE INDEX IF NOT EXISTS range_age ON ranges(touched);
            CREATE TABLE IF NOT EXISTS pins(path TEXT PRIMARY KEY, complete INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS search_exclusions(
                root TEXT NOT NULL, path TEXT NOT NULL, PRIMARY KEY(root,path)
            );
            CREATE TABLE IF NOT EXISTS pin_targets(path TEXT PRIMARY KEY, id TEXT NOT NULL, folder INTEGER NOT NULL);
            -- 0: path-only pending, 1: complete, 2: pending with identity.
            -- Older workers only resume state 0. Keep their invalidations
            -- from converting checked requests to path-only requests.
            CREATE TRIGGER IF NOT EXISTS preserve_pin_target AFTER UPDATE OF complete ON pins
                WHEN new.complete=0 AND EXISTS(SELECT 1 FROM pin_targets WHERE path=new.path)
                BEGIN UPDATE pins SET complete=2 WHERE path=new.path; END;
            UPDATE pins SET complete=2 WHERE complete=0 AND path IN (SELECT path FROM pin_targets);
            CREATE TRIGGER IF NOT EXISTS forget_pin_target AFTER DELETE ON pins
                BEGIN DELETE FROM pin_targets WHERE path=old.path; END;
            CREATE TRIGGER IF NOT EXISTS reset_pin_target AFTER INSERT ON pins
                BEGIN DELETE FROM pin_targets WHERE path=new.path; END;
            CREATE TRIGGER IF NOT EXISTS clear_pin_target AFTER UPDATE OF complete ON pins
                WHEN new.complete=1 BEGIN DELETE FROM pin_targets WHERE path=new.path; END;
            CREATE TABLE IF NOT EXISTS pin_failures(path TEXT PRIMARY KEY, reason TEXT NOT NULL);
            CREATE TRIGGER IF NOT EXISTS forget_pin_failure AFTER DELETE ON pins
                BEGIN DELETE FROM pin_failures WHERE path=old.path; END;
            CREATE TRIGGER IF NOT EXISTS reset_pin_failure AFTER INSERT ON pins
                BEGIN DELETE FROM pin_failures WHERE path=new.path; END;
            CREATE TRIGGER IF NOT EXISTS clear_pin_failure AFTER UPDATE OF complete ON pins
                WHEN new.complete=1 BEGIN DELETE FROM pin_failures WHERE path=new.path; END;
            CREATE TABLE IF NOT EXISTS local_dirs(path TEXT PRIMARY KEY, dir TEXT NOT NULL UNIQUE);
            CREATE TABLE IF NOT EXISTS evicted_blobs(blob TEXT PRIMARY KEY);
            CREATE VIEW IF NOT EXISTS disposable_ranges AS SELECT * FROM ranges r
                WHERE NOT EXISTS(SELECT 1 FROM pending_moves m WHERE m.path=r.path);
            UPDATE files SET pinned=0 WHERE pinned=1;
            UPDATE files SET state='interrupted' WHERE state='editing';
        ",
        )?;
        if history::init(&db).is_err() {
            event!("sync history unavailable");
        }
        // Upgrade the old path-only eviction view atomically. Never release
        // a copy from the original tree on the strength of a new root alone:
        // the cached file ID must also belong to a current child listing.
        // Unary + removes SQLite's column affinity so comparisons against
        // the concatenated path can use the member_path expression index.
        if !db
            .prepare("SELECT 1 FROM sqlite_master WHERE type='view' AND name='pin_coverage'")?
            .exists([])?
        {
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE INDEX IF NOT EXISTS member_path ON members(rtrim(parent,'/')||'/'||name);
                 CREATE VIEW pin_coverage AS
                    SELECT p.path, p.complete=2 AS pending,
                        p.complete<>2 OR coalesce(m.id=t.id AND m.folder=t.folder,0) AS applies,
                        p.complete=2 AND coalesce(d.checked>=0 AND m.id<>'' AND m.id<>t.id,0) AS replaced
                    FROM pins p LEFT JOIN pin_targets t ON p.path=t.path
                    LEFT JOIN members m ON rtrim(m.parent,'/')||'/'||m.name=+t.path
                    LEFT JOIN directories d ON d.path=m.parent;
                 DROP VIEW IF EXISTS disposable_files;
                 CREATE VIEW disposable_files AS SELECT * FROM files f
                    WHERE state='clean' AND pinned=0 AND NOT EXISTS(
                        SELECT 1 FROM pin_coverage p
                        WHERE (p.path='/' OR f.path=p.path OR instr(f.path,p.path||'/')=1)
                        AND (NOT p.replaced OR NOT EXISTS(
                            SELECT 1 FROM members m JOIN directories d ON d.path=m.parent
                            WHERE m.parent=f.parent AND m.id=f.id AND m.folder=0 AND d.checked>=0
                              AND rtrim(m.parent,'/')||'/'||m.name=+f.path))
                    ) AND NOT EXISTS(SELECT 1 FROM pending_moves m WHERE m.path=f.path);
                 COMMIT;",
            )?;
        }
        // Older ranges only recorded the extent length. A live Free up space
        // request also checks the original file length against OneDrive.
        if !db.column_exists(None, "ranges", "total")? {
            db.execute("ALTER TABLE ranges ADD COLUMN total INTEGER", [])?;
        }
        // A crash can leave an unfinished revision beside the acknowledged
        // one. Only the committed journal decides which revision survived.
        {
            let mut referenced = db.prepare(
                "SELECT 1 FROM files WHERE blob=?1 UNION ALL SELECT 1 FROM ranges WHERE blob=?1",
            )?;
            for entry in fs::read_dir(&blobs)? {
                let entry = entry?;
                if let Some(name) = entry.file_name().to_str()
                    && temporary_revision(name)
                    && !referenced.exists([name])?
                {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        // Retry unlinks recorded by committed evictions and replacements.
        let pending = db
            .prepare(
                "SELECT blob FROM evicted_blobs e
            WHERE NOT EXISTS (SELECT 1 FROM files WHERE blob=e.blob)
              AND NOT EXISTS (SELECT 1 FROM ranges WHERE blob=e.blob)",
            )?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut removed = Vec::new();
        for blob in pending {
            ensure!(crate::drive::valid_name(&blob), "Invalid evicted blob");
            match fs::remove_file(blobs.join(&blob)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    event!("eviction cleanup deferred")
                }
                _ => {
                    removed.push(blob);
                }
            }
        }
        if !removed.is_empty() {
            File::open(&blobs)?.sync_all()?;
            let tx = db.unchecked_transaction()?;
            for blob in removed {
                tx.execute("DELETE FROM evicted_blobs WHERE blob=?", [blob])?;
            }
            tx.commit()?;
        }
        revalidate::track_listings(&db)?;
        // Handle pins reset on startup. History and LRU order are best effort.
        // A dedicated WAL connection makes these updates visible immediately
        // without syncing the disk twice per read. Never change synchronous
        // on the journal connection, even temporarily.
        let bookkeeping =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        bookkeeping.pragma_update(None, "synchronous", "NORMAL")?;
        let lookup = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        lifecycle.unlock()?;
        Ok(Self {
            _lock: lock,
            lifecycle,
            pin_progress: Mutex::default(),
            preview_bytes: Default::default(),
            deferred_space: Default::default(),
            downloads: Default::default(),
            live: Default::default(),
            pin_publish: Mutex::default(),
            recent_reads: Default::default(),
            mismatched_copies: Mutex::default(),
            verification_listing: Mutex::default(),
            staged_updates: Arc::default(),
            range_readers: Arc::default(),
            scope: Default::default(),
            profile_path: None,
            use_listing_ids: true,
            fresh_folders: Default::default(),
            active_times: Default::default(),
            buffered_times: Default::default(),
            creations: Default::default(),
            saves: Default::default(),
            time_writes: Default::default(),
            db: TimedMutex::new("sqlite_writer", db),
            lookup: TimedMutex::new("sqlite_reader", lookup),
            bookkeeping: TimedMutex::new("sqlite_bookkeeping", bookkeeping),
            blobs,
            limit,
            video_downloads: Default::default(),
            capacity: Default::default(),
        })
    }

    pub fn bind(&self, drive: &dyn Drive) -> Result<()> {
        self.bind_scope(drive, false)?;
        drive.save_login()
    }

    #[cfg(test)]
    pub(crate) fn fail_next_download(&self, code: i32) {
        *self.capacity.fail_download.lock() = Some(code);
    }

    fn get(db: &Connection, path: &str) -> Result<Option<Entry>> {
        Ok(db
            .query_row("SELECT * FROM files WHERE path=?", [path], Entry::row)
            .optional()?)
    }

    pub fn pending(&self) -> Result<Vec<Entry>> {
        Self::list_pending(&self.db.lock())
    }

    pub fn stats(root: &Path) -> Result<String> {
        let db = Connection::open_with_flags(
            root.join("index.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let mut text = String::new();
        let selection = scope::last_scope(&db)?;
        let selected = if let Some((_, path)) = selection {
            text.push_str(&format!("Selected drive folder: {path:?}\n"));
            path
        } else {
            "/".into()
        };
        for row in db
            .prepare("SELECT path,dir FROM local_dirs ORDER BY path")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        {
            let (path, dir) = row?;
            text.push_str(&format!(
                "Local-only {path:?}: {:?}\n",
                root.join("local-only").join(dir)
            ));
        }
        for (label, table) in [
            ("Clean full files", "files WHERE state='clean'"),
            ("Cached ranges", "ranges"),
        ] {
            let (count, bytes): (i64, i64) = db.query_row(
                &format!("SELECT count(*),coalesce(sum(size),0) FROM {table}"),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            text.push_str(&format!("{label}: {count} ({bytes} bytes)\n"));
        }
        let poll: Option<String> = db
            .query_row("SELECT datetime(checked,'unixepoch') FROM delta", [], |r| {
                r.get(0)
            })
            .optional()?;
        let dirs: i64 = db.query_row(
            "SELECT count(*) FROM directories WHERE checked>=0",
            [],
            |r| r.get(0),
        )?;
        text.push_str(&format!(
            "Cached directories: {dirs}\nLast delta (UTC): {}\n",
            poll.as_deref().unwrap_or("never")
        ));
        for pin in db
            .prepare("SELECT path,complete FROM pins ORDER BY path")?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
        {
            let (path, complete) = pin?;
            let view = if selected == "/" {
                String::new()
            } else if let Ok(name) = scope::relative(&selected, &path) {
                format!(" (mounted as {name:?})")
            } else {
                " (outside selected folder)".into()
            };
            text.push_str(&format!(
                "Pin {path:?}{view}: {}\n",
                match complete {
                    1 => "downloaded",
                    2 => "incomplete; remount the original selection online with delta polling to resume the original item, or cancel with cache unpin while unmounted",
                    _ => "incomplete; run cache pin again",
                }
            ));
        }
        text.push_str(&format!(
            "Local staging space: {} bytes available\n",
            crate::drive::space(root)?.1
        ));
        Ok(text)
    }

    pub fn clear_clean(&self) -> Result<usize> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let blobs = tx
            .prepare(
                "SELECT blob FROM disposable_files UNION ALL SELECT blob FROM disposable_ranges",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.execute_batch(
            "DELETE FROM ranges WHERE blob IN (SELECT blob FROM disposable_ranges);
             DELETE FROM files WHERE path IN (SELECT path FROM disposable_files);",
        )?;
        tx.commit()?;
        for name in &blobs {
            let path = self.blobs.join(name);
            if path.try_exists()? {
                fs::remove_file(path)?;
            }
        }
        Ok(blobs.len())
    }

    /// Shared recovery copies never participate in ordinary cache eviction,
    /// journal retries, or automatic conflict resolution.
    pub fn shared_edits(root: &Path) -> Result<Vec<PathBuf>> {
        Ok(crate::shared_edits::retained(root)?)
    }

    /// Read a shutdown snapshot without waiting for the journal writer.
    pub(crate) fn shutdown_counts(&self) -> Result<(i64, i64, i64, i64, i64)> {
        let shared = Self::shared_edits(self.blobs.parent().unwrap())?.len() as i64;
        let db = self.lookup.try_lock().context("Lookup busy")?;
        Ok(db.query_row(
            "SELECT count(*), count(*) FILTER (WHERE state IN ('queued','locked')),
                    count(*) FILTER (WHERE state IN ('pending','moving','deleting')),
                    count(*) FILTER (WHERE state='conflict'),
                    (SELECT count(*) FROM pending_dirs)+(SELECT count(*) FROM pending_deletes WHERE folder)
             FROM (SELECT state FROM files WHERE state!='clean' UNION ALL SELECT state FROM pending_times UNION ALL SELECT state FROM pending_moves
                   UNION ALL SELECT state FROM pending_deletes WHERE NOT folder)",
            [],
            |row| Ok((row.get::<_,i64>(0)? + shared, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )?)
    }
    /// Inspect a live mount without acquiring the writer lock or running recovery.
    pub fn live_status(root: &Path) -> Result<Vec<Entry>> {
        Ok(Self::live_report(root)?.files)
    }

    pub fn live_report(root: &Path) -> Result<Status> {
        let db = Connection::open_with_flags(
            root.join("index.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let tx = db.unchecked_transaction()?;
        let selected = scope::selected(&tx)?;
        let mut entries = Self::list_pending(&tx)?;
        for entry in &mut entries {
            entry.path = scope::relative(&selected, &entry.path)?.to_owned();
        }
        let mut folders = crate::folders::pending(&tx)?;
        for (path, _) in &mut folders {
            *path = scope::relative(&selected, path)?.into();
        }
        let mut moves = crate::moves::pending(&tx)?;
        for job in &mut moves {
            job.source = scope::relative(&selected, &job.source)?.into();
            job.path = scope::relative(&selected, &job.path)?.into();
        }
        let mut deletes = crate::deletes::pending(&tx)?;
        for job in &mut deletes {
            job.path = scope::relative(&selected, &job.path)?.into();
        }
        let delete_notices = crate::delete_status::notices(&tx)?
            .into_iter()
            .filter_map(|(path, reason, _)| {
                Some((scope::relative(&selected, &path).ok()?.to_owned(), reason))
            })
            .collect();
        let mut times = timestamps::pending(&tx)?;
        for (path, _) in &mut times {
            *path = scope::relative(&selected, path)?.into();
        }
        Ok(Status {
            times,
            files: entries,
            folders,
            moves,
            deletes,
            delete_notices,
        })
    }

    fn list_pending(db: &Connection) -> Result<Vec<Entry>> {
        let mut stmt = db.prepare("SELECT * FROM files WHERE state!='clean' ORDER BY path")?;
        Ok(stmt
            .query_map([], Entry::row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn queued(&self, path: &str) -> Result<Option<Entry>> {
        Ok(Self::get(&self.lookup.lock(), path)?.filter(Entry::queued))
    }

    pub(crate) fn background_upload(&self, drive: &dyn Drive, path: &str) -> Result<Option<Entry>> {
        let entry = Self::get(&self.db.lock(), path)?;
        Ok(entry.filter(|e| e.queued() || self.can_resume(drive, e)))
    }

    pub(crate) fn can_resume(&self, drive: &dyn Drive, entry: &Entry) -> bool {
        entry.state == "pending" && drive.can_resume_upload(&self.blobs.join(&entry.blob))
    }

    pub(crate) fn cached_version(&self, path: &str) -> Result<Version> {
        Self::get(&self.lookup.lock(), path)?
            .and_then(|entry| entry.version)
            .ok_or_else(|| error(libc::ESTALE))
    }

    // A metadata PATCH changes the validator without changing the bytes.
    // Only relabel a full copy of the exact version we updated.
    pub(crate) fn commit_modified(
        &self,
        path: &str,
        old: &Version,
        item: &Item,
        followup: Option<SystemTime>,
    ) -> Result<()> {
        let version = item.version.as_ref().context("Missing timestamp version")?;
        ensure!(
            old.id == version.id && !item.folder,
            "Timestamp target changed"
        );
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        if let Some(entry) = Self::get(&tx, path)?
            && entry.state == "clean"
            && entry.version.as_ref() == Some(old)
        {
            File::open(self.blobs.join(entry.blob))?.set_modified(item.modified)?;
            tx.execute(
                "UPDATE files SET etag=? WHERE path=?",
                params![version.etag, path],
            )?;
        }
        if let Some(modified) = followup {
            // Publish the PATCH and rebase the next touch atomically.
            let next = timestamps::Timestamp {
                version: version.clone(),
                modified,
            };
            let changed = tx.execute(
                "UPDATE pending_times SET job=? WHERE path=? AND state='queued'",
                params![serde_json::to_vec(&next)?, path],
            )?;
            ensure!(changed == 1, "Missing timestamp during publication");
        } else {
            tx.execute("DELETE FROM pending_times WHERE path=?", [path])?;
        }
        Self::store_member(&tx, path, item)?;
        tx.commit()?;
        Ok(())
    }

    // Exchange an unsent delete for an edit of exactly the same version.
    // claim_delete races this transaction; once claimed, never assume that
    // the remote file still exists or that the DELETE can be cancelled.
    pub(crate) fn recreate_lock(&self, path: &str, tmp: NamedTempFile) -> Result<File> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let old = Self::get(&tx, path)?;
        ensure!(
            old.as_ref().is_none_or(|e| e.state == "clean"),
            error(libc::EBUSY)
        );
        let name = tmp.path().file_name().unwrap().to_str().unwrap();
        let changed = tx.execute(
            "INSERT OR REPLACE INTO files
            SELECT path,parent,?2,id,etag,0,?3,'editing',1 FROM pending_deletes
            WHERE path=?1 AND folder=0 AND state='queued'
            AND NOT EXISTS(SELECT 1 FROM pending_deletes WHERE path=?4)",
            params![path, name, now(), split(path).0],
        )?;
        ensure!(changed == 1, error(libc::EBUSY));
        tx.execute("DELETE FROM pending_deletes WHERE path=?", [path])?;
        let mut obsolete = tx
            .prepare("DELETE FROM ranges WHERE path=? RETURNING blob")?
            .query_map([path], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        obsolete.extend(old.map(|entry| entry.blob));
        for blob in &obsolete {
            Self::record_superseded(&tx, blob)?;
        }
        tx.commit()?;
        drop(db);
        let (file, _) = tmp.keep()?;
        for blob in obsolete {
            self.cleanup_superseded(blob);
        }
        event!("write-back lock recreated locally");
        Ok(file)
    }

    // Closing the document before its replacement lock uploads must not
    // force a synchronous upload just to delete it again.
    pub(crate) fn unlink_queued_lock(&self, path: &str) -> Result<bool> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let Some(entry) = Self::get(&tx, path)?.filter(|e| e.queued() && e.version.is_some())
        else {
            return Ok(false);
        };
        let version = entry.version.as_ref().unwrap();
        ensure!(
            !version.id.is_empty() && !matches!(version.etag.trim(), "" | "*"),
            error(libc::ESTALE)
        );
        tx.execute("INSERT INTO pending_deletes SELECT path,parent,0,id,etag,'queued' FROM files WHERE path=?",[path])?;
        tx.execute("DELETE FROM files WHERE path=?", [path])?;
        tx.execute("DELETE FROM delete_notices WHERE path=?", [path])?;
        Self::record_superseded(&tx, &entry.blob)?;
        tx.commit()?;
        drop(db);
        self.cleanup_superseded(entry.blob);
        event!("write-back lock delete queued");
        Ok(true)
    }

    /// An explicit unlink of an unsubmitted creation cancels it locally.
    /// Never delete a remote file that might have appeared under this name.
    pub(crate) fn cancel_creation(&self, path: &str) -> Result<bool> {
        let blob: Option<String> = self
            .db
            .lock()
            .query_row(
                "DELETE FROM files WHERE path=? AND state IN ('queued','locked') AND id IS NULL RETURNING blob",
                [path],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(blob) = blob {
            let _ = fs::remove_file(self.blobs.join(blob));
            event!("write-back creation cancelled");
            return Ok(true);
        }
        Ok(false)
    }

    /// A new edit must not truncate the previous acknowledged save. The
    /// worker checks the inode's dirty flag before touching this queued row.
    pub(crate) fn working_copy(
        &self,
        path: &str,
        truncate: bool,
    ) -> Result<Option<(File, TempPath)>> {
        let Some(entry) = Self::get(&self.lookup.lock(), path)?
            .filter(|entry| entry.queued() || entry.state == "pending")
        else {
            return Ok(None);
        };
        #[cfg(test)]
        if self.capacity.fail_working_copy.swap(false, Relaxed) {
            return Err(io::Error::from_raw_os_error(libc::EDQUOT).into());
        }
        let mut tmp = tempfile::Builder::new()
            .prefix(REVISION_PREFIX)
            .tempfile_in(&self.blobs)?;
        if !truncate {
            let mut previous = File::open(self.blobs.join(entry.blob))?;
            let _reservation =
                self.reserve(previous.metadata()?.len(), true, Some(tmp.as_file()))?;
            io::copy(&mut previous, &mut tmp)?;
        }
        Ok(Some(tmp.into_parts()))
    }

    #[cfg(test)]
    pub(crate) fn deny_next_working_copy(&self) {
        self.capacity.fail_working_copy.store(true, Relaxed);
    }

    fn record_superseded(tx: &rusqlite::Transaction<'_>, blob: &str) -> Result<()> {
        ensure!(crate::drive::valid_name(blob), "Invalid cache blob");
        tx.execute("INSERT OR REPLACE INTO evicted_blobs VALUES(?)", [blob])?;
        Ok(())
    }

    // Startup retries the recorded unlink if cleanup fails after commit.
    pub(crate) fn cleanup_superseded(&self, blob: String) {
        self.cleanup_superseded_batch(vec![blob]);
    }

    fn cleanup_superseded_batch(&self, mut blobs: Vec<String>) {
        let count = blobs.len();
        blobs.retain(|blob| fs::remove_file(self.blobs.join(blob)).is_ok());
        let deferred = blobs.len() != count;
        if (!blobs.is_empty() && self.finish_evictions(blobs).is_err()) || deferred {
            event!("superseded revision cleanup deferred");
        }
    }

    /// Keep the acknowledged blob intact until its replacement is durable.
    /// Switching the journal pointer preserves the remote ID, eTag and locks.
    pub(crate) fn enqueue(&self, path: &str, file: &File, working: Option<TempPath>) -> Result<()> {
        self.enqueue_revision(path, file, working, None, false)
            .map(|_| ())
    }

    // A writer can span publication of its base revision. Only switch the
    // pointer if the journal still refers to the descriptor we copied.
    // Return the old blob when the transfer still needs it by name.
    pub(crate) fn enqueue_revision(
        &self,
        path: &str,
        file: &File,
        working: Option<TempPath>,
        previous: Option<&File>,
        retain: bool,
    ) -> Result<Option<String>> {
        measure("blob_sync", || file.sync_all())?;
        if let Some(mut tmp) = working {
            #[cfg(test)]
            if self.capacity.fail_revision_sync.swap(false, Relaxed) {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC).into());
            }
            File::open(&self.blobs)?.sync_all()?;
            let name = tmp.file_name().unwrap().to_str().unwrap();
            let mut db = self.db.lock();
            let tx = db.transaction()?;
            let old = Self::get(&tx, path)?.context("Missing previous save")?;
            if let Some(previous) = previous {
                let expected = previous.metadata()?;
                let current = self.blobs.join(&old.blob).metadata()?;
                ensure!(
                    expected.dev() == current.dev() && expected.ino() == current.ino(),
                    "Previous save changed"
                );
                ensure!(
                    old.queued() || matches!(old.state.as_str(), "clean" | "pending" | "conflict"),
                    "Unexpected previous save state"
                );
            } else {
                ensure!(old.queued(), "Missing queued save");
            }
            Self::record_superseded(&tx, &old.blob)?;
            // Keep pending/conflict/locked outcomes. If publication won the
            // race, the clean row already has the new conditional version.
            let changed = tx.execute(
                "UPDATE files SET blob=?,size=?,state=CASE WHEN state='clean' THEN 'queued' ELSE state END WHERE path=?",
                params![name, i64::try_from(file.metadata()?.len())?, path],
            )?;
            ensure!(changed == 1, "Could not replace queued save");
            tx.commit()?;
            tmp.disable_cleanup(true);
            drop(db);
            if retain {
                return Ok(Some(old.blob));
            }
            self.cleanup_superseded(old.blob);
        } else {
            ensure!(!retain, "Missing private revision");
            self.queue_edit(path)?;
        }
        event!("write-back queued");
        Ok(None)
    }

    pub(crate) fn observe_folders(&self, dir: &str, items: &Listing) -> Vec<String> {
        let mut ids = self.fresh_folders.lock();
        let current = items
            .iter()
            .filter(|(_, item)| item.folder)
            .filter_map(|(name, item)| Some((name.clone(), item.version.as_ref()?.id.clone())))
            .collect();
        let previous = ids.insert(dir.into(), current).unwrap_or_default();
        let detached: Vec<_> = previous
            .into_iter()
            .filter(|(name, id)| ids[dir].get(name) != Some(id))
            .map(|(name, _)| format!("{}/{name}", dir.trim_end_matches('/')))
            .collect();
        for path in &detached {
            ids.remove(path);
            let descendants: Vec<_> = ids
                .range(format!("{path}/")..format!("{path}0"))
                .map(|(key, _)| key.clone())
                .collect();
            for key in descendants {
                ids.remove(&key);
            }
        }
        detached
    }

    pub(crate) fn remember_folder(&self, path: &str, item: &Item) {
        if !self.use_listing_ids
            && item.folder
            && let Some(v) = &item.version
        {
            let (dir, name) = split(path);
            self.fresh_folders
                .lock()
                .entry(dir.into())
                .or_default()
                .insert(name.into(), v.id.clone());
        }
    }

    pub(crate) fn observed_parent(&self, db: &Connection, path: &str) -> Result<Option<String>> {
        let parent = split(path).0;
        if parent == self.root() {
            return Ok(None);
        }
        if !self.use_listing_ids {
            if db
                .prepare_cached("SELECT 1 FROM pending_dirs WHERE path=?")?
                .exists([parent])?
            {
                return Ok(None);
            }
            let (dir, name) = split(parent);
            return Ok(self
                .fresh_folders
                .lock()
                .get(dir)
                .and_then(|entries| entries.get(name))
                .cloned());
        }
        let (dir, name) = split(parent);
        Ok(db
            .query_row(
                "SELECT id FROM members WHERE parent=? AND name=? AND folder=1
             AND NOT EXISTS(SELECT 1 FROM pending_dirs WHERE path=?)",
                params![dir, name, parent],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn creation_parent(db: &Connection, path: &str) -> Result<Option<String>> {
        Ok(db
            .query_row(
                "SELECT id FROM creation_parents WHERE path=?",
                [path],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn require_cached_parent(&self, path: &str) -> Result<()> {
        let parent = split(path).0;
        if parent != self.root()
            && (self.pending_folder(parent)?
                || self.observed_parent(&self.lookup.lock(), path)?.is_none())
        {
            bail!(error(libc::ENETDOWN));
        }
        Ok(())
    }

    fn locked_content(
        db: &Connection,
        entry: &Entry,
    ) -> Result<Option<crate::drive::UploadContent>> {
        let Some(v) = &entry.version else {
            return Ok(None);
        };
        Ok(db
            .query_row(
                "SELECT ctag,size FROM locked_content WHERE path=? AND id=? AND etag=?",
                params![entry.path, v.id, v.etag],
                |row| {
                    Ok(crate::drive::UploadContent {
                        tag: row.get(0)?,
                        size: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// A closed temporary file supersedes an in-flight save. Keep the
    /// destination's uncertain state and original validator until the server
    /// replies. On interruption, recovery sees the latest bytes as pending.
    pub(crate) fn replace_upload(&self, from: &str, to: &str) -> Result<Option<String>> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let Some(old) = Self::get(&tx, to)?.filter(|e| e.state == "pending") else {
            return Ok(None);
        };
        let Some(new) =
            Self::get(&tx, from)?.filter(|e| e.state == "queued" && e.version.is_none())
        else {
            return Ok(None);
        };
        let source_parent = Self::creation_parent(&tx, from)?;
        for parent in [
            Self::creation_parent(&tx, to)?,
            self.observed_parent(&tx, to)?,
        ]
        .into_iter()
        .flatten()
        {
            if source_parent.as_ref().is_some_and(|id| id != &parent) {
                bail!(error(libc::ESTALE));
            }
        }
        // The transfer can still reopen its immutable blob by name. Its
        // worker performs the recorded unlink only after the request ends.
        Self::record_superseded(&tx, &old.blob)?;
        tx.execute("DELETE FROM files WHERE path=?", [from])?;
        let size = self.blobs.join(&new.blob).metadata()?.len();
        let changed = tx.execute(
            "UPDATE files SET blob=?,size=?,touched=?,pinned=0
             WHERE path=? AND state='pending'",
            params![new.blob, i64::try_from(size)?, now(), to],
        )?;
        ensure!(changed == 1, "Missing active upload");
        tx.commit()?;
        Ok(Some(old.blob))
    }

    /// Fold an editor's never-uploaded temporary file into its final name.
    /// Either the old names or the new save survive a crash, never a gap.
    pub(crate) fn retarget(&self, from: &str, to: &str, target: Option<&Version>) -> Result<()> {
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let old = Self::get(&tx, to)?;
        if old
            .as_ref()
            .is_some_and(|e| e.state != "clean" && !e.queued())
        {
            bail!(error(libc::EBUSY));
        }
        let mut parent_id = self.observed_parent(&tx, to)?;
        for path in [from, to] {
            if split(path).0 == split(to).0
                && let Some(id) = Self::creation_parent(&tx, path)?
            {
                if parent_id.as_ref().is_some_and(|old| old != &id) {
                    bail!(error(libc::ESTALE));
                }
                parent_id = Some(id);
            }
        }
        // Deleting the destination clears its verified content via a trigger.
        // Only carry it forward for a replacement with the same remote base.
        let locked = match &old {
            Some(entry) if entry.state == "locked" && entry.version.as_ref() == target => {
                Self::locked_content(&tx, entry)?
            }
            _ => None,
        };
        self.clear_ranges(&tx, to)?;
        tx.execute("DELETE FROM files WHERE path=?", [to])?;
        // An editor's temporary name can change on every save. The lock
        // applies to the destination, just like the original ID and eTag.
        let state = if old.as_ref().is_some_and(|e| e.state == "locked") {
            "locked"
        } else {
            "queued"
        };
        let count = tx.execute(
            "UPDATE files SET path=?,parent=?,id=?,etag=?,touched=?,state=?
             WHERE path=? AND state IN ('queued','locked') AND id IS NULL",
            params![
                to,
                split(to).0,
                target.map(|v| &v.id),
                target.map(|v| &v.etag),
                now(),
                state,
                from
            ],
        )?;
        ensure!(count == 1, "Missing queued temporary file");
        if let (Some(v), Some(content)) = (target, locked) {
            tx.execute(
                "INSERT INTO locked_content VALUES (?,?,?,?,?)",
                params![to, v.id, v.etag, content.tag, content.size],
            )?;
        }
        tx.execute("DELETE FROM creation_parents WHERE path=?", [from])?;
        if let Some(id) = parent_id {
            tx.execute(
                "INSERT OR REPLACE INTO creation_parents VALUES(?,?)",
                params![to, id],
            )?;
        }
        tx.commit()?;
        if let Some(old) = old {
            let _ = fs::remove_file(self.blobs.join(old.blob));
        }
        event!("write-back retargeted");
        Ok(())
    }

    /// Namespace changes must never hide, overwrite or strand a journal entry.
    /// Include descendants, matching path components literally (including % and _).
    pub(crate) fn require_clean(&self, path: &str) -> Result<()> {
        self.require_no_edits(path)?;
        self.require_no_deletes(path)
    }

    pub(crate) fn require_no_deletes(&self, path: &str) -> Result<()> {
        Self::check_deletes(&self.lookup.lock(), path)
    }

    fn check_deletes(db: &Connection, path: &str) -> Result<()> {
        let base = path.trim_end_matches('/');
        if db
            .prepare_cached("SELECT 1 FROM pending_deletes WHERE path>=?1 AND path<?2")?
            .exists(params![format!("{base}/"), format!("{base}0")])?
        {
            bail!(error(libc::EBUSY));
        }
        let mut exact = db.prepare_cached("SELECT 1 FROM pending_deletes WHERE path=?")?;
        let mut current = path;
        while current != "/" {
            if exact.exists([current])? {
                bail!(error(libc::EBUSY));
            }
            current = split(current).0;
        }
        Ok(())
    }

    pub(crate) fn require_no_edits(&self, path: &str) -> Result<()> {
        if self
            .buffered_times
            .lock()
            .keys()
            .any(|p| Path::new(p).starts_with(path))
        {
            bail!(error(libc::EBUSY));
        }
        Self::check_edits(&self.db.lock(), path)
    }

    fn check_edits(db: &Connection, path: &str) -> Result<()> {
        let busy: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM files WHERE state!='clean'
               AND (path=?1 OR instr(path,?2)=1)
               UNION ALL SELECT 1 FROM pending_dirs WHERE path=?1 OR instr(path,?2)=1
               UNION ALL SELECT 1 FROM pending_deletes WHERE state='recycling' AND instr(path,?2)=1
               UNION ALL SELECT 1 FROM pending_times WHERE path=?1 OR instr(path,?2)=1
               UNION ALL SELECT 1 FROM pending_moves WHERE path=?1 OR source=?1
                OR instr(path,?2)=1 OR instr(source,?2)=1)",
            params![path, format!("{}/", path.trim_end_matches('/'))],
            |r| r.get(0),
        )?;
        if busy {
            bail!(error(libc::EBUSY));
        }
        Ok(())
    }

    pub(crate) fn pinned(&self, path: &str) -> Result<(Version, PathBuf)> {
        let entry = self.db.lock().query_row(
            "SELECT * FROM files WHERE path=? AND pinned=1 AND state='clean'",
            [path],
            Entry::row,
        )?;
        Ok((
            entry.version.context("Missing pinned version")?,
            self.blobs.join(entry.blob),
        ))
    }

    /// Remove an obsolete clean copy. Open readers retain their file descriptor.
    pub(crate) fn discard(&self, path: &str) -> Result<()> {
        let db = self.db.lock();
        self.clear_ranges(&db, path)?;
        if let Some(entry) = Self::get(&db, path)? {
            if entry.state != "clean" {
                bail!(error(libc::EBUSY));
            }
            db.execute("DELETE FROM files WHERE path=?", [path])?;
            let _ = fs::remove_file(self.blobs.join(entry.blob));
        }
        Ok(())
    }

    /// Reserve both names and transfer the complete source to the move
    /// journal atomically. Open destination readers retain their old fd.
    pub(crate) fn queue_replacement(
        &self,
        from: &str,
        to: &str,
        item: &Item,
        target: &Version,
        temporary_pin: bool,
    ) -> Result<()> {
        let version = item
            .version
            .as_ref()
            .context("Missing replacement source")?;
        ensure!(
            !item.folder && from != to && version.id != target.id,
            error(libc::ESTALE)
        );
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let parent = self.observed_parent(&tx, to)?;
        ensure!(
            split(to).0 == self.root() || parent.is_some(),
            error(libc::ESTALE)
        );
        let saved = Self::get(&tx, from)?.context("Missing replacement copy")?;
        ensure!(
            saved.state == "clean"
                && saved.version.as_ref() == Some(version)
                && self.blobs.join(&saved.blob).metadata()?.len() == item.size,
            error(libc::ESTALE)
        );
        let mut obsolete = tx
            .prepare("DELETE FROM ranges WHERE path=? RETURNING blob")?
            .query_map([to], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if let Some(old) = Self::get(&tx, to)? {
            ensure!(old.state == "clean", error(libc::EBUSY));
            tx.execute("DELETE FROM files WHERE path=?", [to])?;
            obsolete.push(old.blob);
        }
        for blob in &obsolete {
            Self::record_superseded(&tx, blob)?;
        }
        tx.execute(
            "INSERT INTO pending_moves(path,source,parent,source_parent,item,parent_id,state,replacement)
             VALUES(?,?,?,?,?,?,'queued',?)",
            params![to, from, split(to).0, split(from).0, serde_json::to_vec(item)?, parent,
                serde_json::to_vec(target)?],
        )?;
        Self::rekey(&tx, from, to, version, version)?;
        if temporary_pin {
            // pending_moves now protects the blob from eviction.
            tx.execute("UPDATE files SET pinned=0 WHERE path=?", [to])?;
        }
        tx.commit()?;
        drop(db);
        if !obsolete.is_empty() {
            self.cleanup_superseded_batch(obsolete);
        }
        event!("write-back replacement queued");
        Ok(())
    }

    /// Only relabel bytes belonging to the exact source version we moved.
    /// Other clean entries remain subject to the usual version check and LRU.
    pub(crate) fn moved(
        &self,
        from: &str,
        to: &str,
        old: &Version,
        new: &Version,
        moved: &Item,
    ) -> Result<()> {
        let folder = moved.folder;
        self.discard(to)?;
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        Self::rekey(&tx, from, to, old, new)?;
        if folder && self.use_listing_ids {
            // Open directory handles follow the rename. A child creation
            // need not re-list the directory containing the moved folder.
            let (src, name) = split(from);
            tx.execute(
                "DELETE FROM members WHERE parent=? AND name=? AND id=?",
                params![src, name, old.id],
            )?;
            let (dst, name) = split(to);
            tx.execute(
                "INSERT OR REPLACE INTO members VALUES(?,?,?,1)",
                params![dst, name, new.id],
            )?;
            tx.execute(
                "DELETE FROM members WHERE parent=?1 OR instr(parent,?1||'/')=1",
                [to],
            )?;
            tx.execute("UPDATE members SET parent=?2||substr(parent,length(?1)+1) WHERE parent=?1 OR instr(parent,?1||'/')=1",params![from,to])?;
        }
        tx.commit()?;
        self.completed_size(&db, "move", to, Some(from), (!folder).then_some(moved.size));
        if folder && !self.use_listing_ids {
            let mut ids = self.fresh_folders.lock();
            let (src, name) = split(from);
            if let Some(entries) = ids.get_mut(src) {
                entries.remove(name);
            }
            let children = ids.remove(from);
            ids.remove(to);
            let prefix = format!("{from}/");
            let descendants: Vec<_> = ids
                .iter()
                .filter_map(|(path, id)| {
                    path.strip_prefix(&prefix)
                        .map(|suffix| (format!("{to}/{suffix}"), id.clone()))
                })
                .collect();
            let dst = format!("{to}/");
            ids.retain(|path, _| {
                path != from && !path.starts_with(&prefix) && !path.starts_with(&dst)
            });
            ids.extend(descendants);
            if let Some(children) = children {
                ids.insert(to.into(), children);
            }
            let (dir, name) = split(to);
            ids.entry(dir.into())
                .or_default()
                .insert(name.into(), new.id.clone());
        }
        Ok(())
    }

    pub(crate) fn rekey(
        tx: &rusqlite::Transaction<'_>,
        from: &str,
        to: &str,
        old: &Version,
        new: &Version,
    ) -> Result<()> {
        tx.execute(
            "UPDATE files SET path=?,parent=?,id=?,etag=?
             WHERE path=? AND state='clean' AND id=? AND etag=?",
            params![to, split(to).0, new.id, new.etag, from, old.id, old.etag],
        )?;
        tx.execute(
            "UPDATE ranges SET path=?,id=?,etag=? WHERE path=? AND id=? AND etag=?",
            params![to, new.id, new.etag, from, old.id, old.etag],
        )?;
        Ok(())
    }

    pub fn unsynced(&self, path: &str) -> Result<Option<Item>> {
        let db = self.lookup.lock();
        if let Some(folder) = crate::folders::lookup(&db, path)? {
            return Ok(Some(folder));
        }
        let Some(entry) = Self::get(&db, path)?.filter(|e| e.state != "clean") else {
            return Ok(None);
        };
        let file = File::open(self.blobs.join(entry.blob)).context("Missing unsynced file")?;
        Ok(Some(Item::local(&file)?))
    }

    pub fn overlay(&self, parent: &str, entries: &mut Listing) -> Result<()> {
        // Read all journals at one WAL snapshot, even while an unrelated
        // upload is committing. A replaced edit can lose its blob after
        // the snapshot starts. Retry under the writer lock in that case.
        {
            let mut reader = self.lookup.lock();
            let tx = reader.transaction()?;
            match self.overlay_from(&tx, parent, entries) {
                Err(err)
                    if err
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
                result => return result,
            }
        }
        self.overlay_from(&self.db.lock(), parent, entries)
    }

    fn overlay_from(&self, db: &Connection, parent: &str, entries: &mut Listing) -> Result<()> {
        // Open the blobs before mutating entries so a retry starts clean.
        let mut files = Listing::new();
        let mut stmt =
            db.prepare_cached("SELECT * FROM files WHERE parent=? AND state!='clean'")?;
        for row in stmt.query_map([parent], Entry::row)? {
            let e = row?;
            let f = File::open(self.blobs.join(e.blob)).context("Missing unsynced file")?;
            files.insert(split(&e.path).1.into(), Item::local(&f)?);
        }
        crate::folders::overlay(db, parent, entries)?;
        crate::moves::overlay(db, parent, entries)?;
        for path in db
            .prepare_cached("SELECT path FROM pending_deletes WHERE parent=?")?
            .query_map([parent], |row| row.get::<_, String>(0))?
        {
            entries.remove(split(&path?).1);
        }
        entries.extend(files);
        Ok(())
    }

    /// Called under the inode's live lock. Saved blobs are already protected
    /// from eviction by the journal. If the reader outlasts the transfer,
    /// publish_upload pins the clean copy in the same transaction.
    pub(crate) fn open_reader(&self, path: &str, item: Option<&Item>) -> Result<Option<File>> {
        if item.is_some_and(|i| i.version.is_none()) {
            self.relative(path)?;
            let entry = Self::get(&self.lookup.lock(), path)?;
            if let Some(entry) = entry.filter(|e| e.queued() || e.state == "pending") {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(self.blobs.join(entry.blob))?;
                event!("cache hit unsynced=true");
                activity::HITS.fetch_add(1, Relaxed);
                return Ok(Some(file));
            }
        }
        self.cached(path, item, false)
    }

    /// Pin a complete cached copy, including any local changes. A miss does
    /// not allocate a file or require network access.
    pub fn cached(&self, path: &str, remote: Option<&Item>, write: bool) -> Result<Option<File>> {
        // The profile can also hold data for folders outside this mount.
        self.relative(path)?;
        let version = remote.and_then(|m| m.version.as_ref());
        // Foreground opens, truncation and pin publication hold filesystem
        // locks. Leave full-file hashing to the refresh and pin workers.
        let db = if let Some(db) = self.db.try_lock() {
            db
        } else {
            // Range-only reads do not need a writer just to discover a miss.
            if !write && Self::get(&self.lookup.lock(), path)?.is_none() {
                return Ok(None);
            }
            self.db.lock()
        };
        if let Some(e) = Self::get(&db, path)? {
            let blob = self.blobs.join(&e.blob);
            let dirty = e.state != "clean";
            if dirty && write && !e.queued() {
                bail!(error(libc::EBUSY));
            }
            if dirty
                || (version.is_some()
                    && version == e.version.as_ref()
                    && blob
                        .metadata()
                        .is_ok_and(|m| Some(m.len()) == remote.map(|r| r.size)))
            {
                let file = OpenOptions::new().read(true).write(true).open(blob)?;
                event!("cache hit unsynced={dirty}");
                activity::HITS.fetch_add(1, Relaxed);
                self.bookkeeping.lock().execute(
                    "UPDATE files SET touched=?, pinned=1 WHERE path=?",
                    params![now(), path],
                )?;
                return Ok(Some(file));
            }
        }
        Ok(None)
    }

    /// Only complete files enter the write journal. Range blobs have their
    /// own index and can never be selected as the source of an upload.
    pub fn acquire(
        &self,
        drive: &dyn Drive,
        path: &str,
        remote: Option<&Item>,
        truncate: bool,
        write: bool,
    ) -> Result<File> {
        if let Some(file) = self.cached(path, remote, write)? {
            return Ok(file);
        }
        let tmp = self.stage_for(drive, path, remote, truncate, write)?;
        self.install(path, remote, truncate, tmp)
    }

    #[cfg(test)]
    pub(crate) fn stage(
        &self,
        drive: &dyn Drive,
        path: &str,
        remote: Option<&Item>,
        truncate: bool,
    ) -> Result<NamedTempFile> {
        self.stage_for(drive, path, remote, truncate, false)
    }

    pub(crate) fn stage_for(
        &self,
        drive: &dyn Drive,
        path: &str,
        remote: Option<&Item>,
        truncate: bool,
        write: bool,
    ) -> Result<NamedTempFile> {
        let admission = if write {
            Admission::Save
        } else {
            Admission::Download
        };
        self.stage_checked(drive, path, remote, truncate, admission, &|| Ok(()))
    }

    pub(crate) fn stage_checked(
        &self,
        drive: &dyn Drive,
        path: &str,
        remote: Option<&Item>,
        truncate: bool,
        admission: Admission,
        wanted: &dyn Fn() -> Result<()>,
    ) -> Result<NamedTempFile> {
        let editing = remote.is_none() || truncate;
        // Reserving a full download may evict other locally readable files.
        // Offline cache misses cannot be satisfied regardless of free space.
        if !editing && (drive.offline() || drive.disconnected()) {
            bail!(error(libc::ENETDOWN));
        }
        let version = remote.and_then(|m| m.version.as_ref());
        let mut tmp = tempfile::Builder::new()
            .prefix(REVISION_PREFIX)
            .tempfile_in(&self.blobs)?;
        event!("cache miss download={}", !editing);
        if !editing {
            let total = remote.context("Missing remote metadata")?.size;
            let _reservation = self.reserve_with_reclaim(
                total,
                matches!(admission, Admission::Save | Admission::WritableOpen),
                Some(tmp.as_file()),
                !matches!(admission, Admission::SpareSpace),
            )?;
            activity::MISSES.fetch_add(1, Relaxed);
            let source = self.move_source(path)?;
            let relative = self.relative(path)?;
            let transfer = match admission {
                Admission::Save => self.live.start(relative, false, total, 0, false),
                _ => self.live.download(relative, total),
            };
            let result = crate::logging::foreground::measure("download", || {
                drive.download_checked(
                    self.relative(source.as_deref().unwrap_or(path))?,
                    version.context("Missing version")?,
                    tmp.as_file_mut(),
                    &|| {
                        transfer.check()?;
                        wanted()
                    },
                )
            });
            transfer.finish()?;
            result?;
            wanted()?;
            ensure!(
                Some(tmp.as_file().metadata()?.len()) == remote.map(|r| r.size),
                "Incomplete download"
            );
            // getattr on an open full copy reads the staging file's metadata.
            // Keep it consistent with the remote listing and range reads.
            if let Some(item) = remote {
                tmp.as_file().set_modified(item.modified)?;
            }
        }
        tmp.as_file().sync_all()?;
        File::open(&self.blobs)?.sync_all()?;
        Ok(tmp)
    }

    /// Caller holds the inode lock and has rechecked any live pin download.
    pub(crate) fn install(
        &self,
        path: &str,
        remote: Option<&Item>,
        truncate: bool,
        tmp: NamedTempFile,
    ) -> Result<File> {
        self.install_checked(path, remote, truncate, tmp, None)
    }

    pub(crate) fn install_checked(
        &self,
        path: &str,
        remote: Option<&Item>,
        truncate: bool,
        tmp: NamedTempFile,
        expected_parent: Option<&str>,
    ) -> Result<File> {
        self.install_with_bytes(path, remote, truncate, tmp, expected_parent, None)
    }

    pub(crate) fn install_with_bytes(
        &self,
        path: &str,
        remote: Option<&Item>,
        truncate: bool,
        tmp: NamedTempFile,
        expected_parent: Option<&str>,
        retrieved: Option<u64>,
    ) -> Result<File> {
        let version = remote.and_then(|m| m.version.as_ref());
        let editing = remote.is_none() || truncate;
        if editing {
            self.flush_time_for(path)?;
        }
        let name = tmp.path().file_name().unwrap().to_str().unwrap();
        let mut conn = self.db.lock();
        let db = conn.transaction()?;
        let parent_id = if remote.is_none() {
            self.observed_parent(&db, path)?
        } else {
            None
        };
        if expected_parent.is_some() && parent_id.as_deref() != expected_parent {
            bail!(error(libc::ESTALE));
        }
        let old = Self::get(&db, path)?;
        ensure!(
            old.as_ref().is_none_or(|e| e.state == "clean"),
            "Outstanding edit"
        );
        if editing {
            Self::supersede_time(&db, path, version)?;
        }
        // Keep the old extents readable if SQLite rolls back the install.
        let mut obsolete = db
            .prepare("SELECT blob FROM ranges WHERE path=?")?
            .query_map([path], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if let Some(old) = old {
            obsolete.push(old.blob);
        }
        for blob in &obsolete {
            Self::record_superseded(&db, blob)?;
        }
        db.execute("DELETE FROM ranges WHERE path=?", [path])?;
        db.execute(
            "INSERT OR REPLACE INTO files VALUES (?,?,?,?,?,?,?,?,1)",
            params![
                path,
                split(path).0,
                name,
                version.map(|v| &v.id),
                version.map(|v| &v.etag),
                i64::try_from(tmp.as_file().metadata()?.len())?,
                now(),
                if editing { "editing" } else { "clean" }
            ],
        )?;
        if let Some(id) = parent_id {
            db.execute(
                "INSERT OR REPLACE INTO creation_parents VALUES(?,?)",
                params![path, id],
            )?;
        }
        measure("install_commit", || db.commit())?;
        let (file, _) = tmp.keep()?;
        if let Some(item) = remote.filter(|_| !editing) {
            DownloadEvent::new(path, item, item.size, retrieved.unwrap_or(item.size))
                .record(self, &conn);
        }
        drop(conn);
        self.cleanup_superseded_batch(obsolete);
        Ok(file)
    }

    /// Publish a verified staged download and clear exactly the reviewed
    /// conflict in one transaction. Never unlink the only local edit until
    /// both the replacement blob and the new journal row are durable.
    pub(crate) fn replace_conflict(
        &self,
        path: &str,
        old: &str,
        item: &Item,
        staged: NamedTempFile,
    ) -> Result<()> {
        let v = item.version.as_ref().context("Missing online version")?;
        ensure!(
            !item.folder
                && !v.id.is_empty()
                && !v.etag.is_empty()
                && staged.as_file().metadata()?.len() == item.size,
            "Unverified file"
        );
        let new = staged.path().file_name().unwrap().to_str().unwrap();
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        let changed = tx.execute(
            "UPDATE files SET blob=?,id=?,etag=?,size=?,touched=?,state='clean'
             WHERE path=? AND state='conflict' AND blob=? AND pinned=0",
            params![
                new,
                v.id,
                v.etag,
                i64::try_from(item.size)?,
                now(),
                path,
                old
            ],
        )?;
        ensure!(changed == 1, "Conflict changed or still open");
        let ranges = tx
            .prepare("DELETE FROM ranges WHERE path=? RETURNING blob")?
            .query_map([path], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Self::store_member(&tx, path, item)?;
        staged.keep()?;
        tx.commit()?;
        DownloadEvent::new(path, item, item.size, item.size).record(self, &db);
        drop(db);
        for blob in std::iter::once(old).chain(ranges.iter().map(String::as_str)) {
            if fs::remove_file(self.blobs.join(blob)).is_err() {
                event!("could not remove superseded cache blob");
            }
        }
        Ok(())
    }

    fn clear_ranges(&self, db: &Connection, path: &str) -> Result<()> {
        let mut stmt = db.prepare("SELECT blob FROM ranges WHERE path=?")?;
        for name in stmt.query_map([path], |row| row.get::<_, String>(0))? {
            let file = self.blobs.join(name?);
            if file.try_exists()? {
                fs::remove_file(file)?;
            }
        }
        db.execute("DELETE FROM ranges WHERE path=?", [path])?;
        Ok(())
    }

    /// Load the extent containing `offset`. Only one version of a path is
    /// indexed at a time. Clip to the gap containing `offset`: a header,
    /// an older mount or a seek may have left an unaligned boundary.
    fn memory_preview(&self, bytes: Vec<u8>) -> RangeData {
        let budget = self
            .preview_bytes
            .fetch_update(Relaxed, Relaxed, |used| {
                used.checked_add(bytes.capacity())
                    .filter(|n| *n <= 32 * 1024 * 1024)
            })
            .ok()
            .map(|_| self.preview_bytes.clone());
        RangeData::Memory(Preview { bytes, budget })
    }

    /// Shared keys are outside the absolute drive path namespace. They
    /// participate in normal range eviction but never in ordinary lookups,
    /// offline pins, or pending moves. Only shared read workers may use them.
    pub(crate) fn shared_key(destination: &str, path: &str, item: &Item) -> Result<String> {
        Ok(format!(
            "shared:{}",
            serde_json::to_string(&(destination, path, &item.version, item.size))?
        ))
    }

    pub(crate) fn shared_extent(
        &self,
        destination: &str,
        path: &str,
        item: &Item,
        span: std::ops::Range<u64>,
        fetch: impl FnMut(u64, &mut [u8]) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let key = Self::shared_key(destination, path, item)?;
        let offset = span.start;
        let extent = self.extent(fetch, &key, item, offset, span)?;
        let mut bytes = vec![0; (extent.end() - offset).min(MAX_READ_AHEAD) as usize];
        extent.read(&mut bytes, offset - extent.start)?;
        Ok(bytes)
    }

    fn extent(
        &self,
        mut fetch: impl FnMut(u64, &mut [u8]) -> Result<()>,
        path: &str,
        item: &Item,
        offset: u64,
        planned: std::ops::Range<u64>,
    ) -> Result<Extent> {
        let version = item.version.as_ref().context("Missing file version")?;
        let mut start = planned.start;
        let end = {
            let db = self.db.lock();
            let previous: Option<Version> = db
                .query_row(
                    "SELECT id,etag FROM ranges WHERE path=? LIMIT 1",
                    [path],
                    |r| {
                        Ok(Version {
                            id: r.get(0)?,
                            etag: r.get(1)?,
                        })
                    },
                )
                .optional()?;
            if previous.as_ref().is_some_and(|v| v != version) {
                self.clear_ranges(&db, path)?;
            }
            let hit: Option<(i64,i64,String)> = db.query_row(
                "SELECT start,size,blob FROM ranges WHERE path=? AND start<=? ORDER BY start DESC LIMIT 1",
                params![path,i64::try_from(offset)?], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))
            ).optional()?;
            if let Some((base, len, blob)) = hit {
                let (base, len) = (u64::try_from(base)?, u64::try_from(len)?);
                if offset < base + len {
                    let file = self.blobs.join(&blob);
                    if file.metadata().is_ok_and(|m| m.len() == len) {
                        let file = File::open(file)?;
                        if let Err(e) = self.bookkeeping.lock().execute(
                            "UPDATE ranges SET touched=? WHERE blob=?",
                            params![now(), blob],
                        ) && e.sqlite_error_code() != Some(rusqlite::ErrorCode::DiskFull)
                        {
                            return Err(e.into());
                        }
                        event!("range hit offset={base} bytes={len}");
                        activity::HITS.fetch_add(1, Relaxed);
                        return Ok(Extent {
                            start: base,
                            size: len,
                            data: RangeData::Disk(file),
                        });
                    }
                    db.execute("DELETE FROM ranges WHERE blob=?", [&blob])?;
                    if file.try_exists()? {
                        fs::remove_file(file)?;
                    }
                    // There may be a still-valid range just before this one.
                    start = start.max(base);
                } else {
                    start = start.max(base + len);
                }
            }
            let next: Option<i64> = db.query_row(
                "SELECT min(start) FROM ranges WHERE path=? AND start>?",
                params![path, i64::try_from(offset)?],
                |r| r.get(0),
            )?;
            planned.end.min(next.map(|n| n as u64).unwrap_or(u64::MAX))
        };
        let size = end - start;
        let mut bytes = vec![0; size as usize];
        event!("range miss offset={start} bytes={size}");
        activity::MISSES.fetch_add(1, Relaxed);
        fetch(start, &mut bytes)?;
        // A preview must remain readable even when there is no room to
        // persist it. Never consume the journal reserve for a temporary range.
        let reservation = (size <= self.limit).then(|| self.reserve(size, false, None));
        let Some(Ok(reservation)) = reservation else {
            return Ok(Extent {
                start,
                size,
                data: self.memory_preview(bytes),
            });
        };
        let persisted = (|| -> io::Result<_> {
            let mut tmp = tempfile::Builder::new()
                .prefix(REVISION_PREFIX)
                .tempfile_in(&self.blobs)?;
            tmp.write_all(&bytes)?;
            tmp.as_file().sync_data()?;
            Ok(tmp)
        })();
        drop(reservation);
        let tmp = match persisted {
            Ok(tmp) => tmp,
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)) => {
                return Ok(Extent {
                    start,
                    size,
                    data: self.memory_preview(bytes),
                });
            }
            Err(e) => return Err(e.into()),
        };
        let name = tmp.path().file_name().unwrap().to_str().unwrap();
        let file = {
            let db = self.db.lock();
            // While staged updates protect open ranges, avoid growing the
            // protected set past the fixed budget. Serialize with insertion.
            let staged = self.staged_updates.load(Relaxed);
            if staged > 0
                && self.limit != i64::MAX as u64
                && self.range_readers.active()
                && Self::disposable_bytes_in(&db)?
                    .saturating_add(staged)
                    .saturating_add(size)
                    > self.limit
            {
                return Ok(Extent {
                    start,
                    size,
                    data: self.memory_preview(bytes),
                });
            }
            let insertion = db.execute(
                "INSERT INTO ranges(path,id,etag,start,size,blob,touched,total) VALUES (?,?,?,?,?,?,?,?)",
                params![
                    path,
                    version.id,
                    version.etag,
                    i64::try_from(start)?,
                    i64::try_from(size)?,
                    name,
                    now(),
                    i64::try_from(item.size)?
                ],
            );
            if let Err(e) = insertion {
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
                    return Ok(Extent {
                        start,
                        size,
                        data: self.memory_preview(bytes),
                    });
                }
                return Err(e.into());
            }
            tmp.keep()?.0
        };
        self.evict()?;
        Ok(Extent {
            start,
            size,
            data: RangeData::Disk(file),
        })
    }

    pub fn read_range(
        &self,
        drive: &dyn Drive,
        path: &str,
        item: &Item,
        window: &mut Window,
        offset: u64,
        dest: &mut [u8],
    ) -> Result<usize> {
        let count = self.read_range_with(
            path,
            item,
            window,
            offset,
            dest,
            false,
            |source, start, bytes| drive.read_range(source, item, start, bytes),
        )?;
        window.download.delivered(offset, count);
        Ok(count)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_range_with(
        &self,
        path: &str,
        item: &Item,
        window: &mut Window,
        offset: u64,
        dest: &mut [u8],
        video_probe: bool,
        fetch: impl Fn(&str, u64, &mut [u8]) -> Result<()>,
    ) -> Result<usize> {
        self.relative(path)?;
        let count = item.size.saturating_sub(offset).min(dest.len() as u64) as usize;
        let mut done = 0;
        while done < count {
            let pos = offset + done as u64;
            if window
                .current
                .as_ref()
                .is_none_or(|e| pos < e.start || pos >= e.end())
            {
                let requested = (count - done) as u64;
                let planned = if video_probe {
                    // Avoid both the small-file shortcut and streaming read-ahead.
                    pos..pos + requested.max(HEADER).min(item.size - pos)
                } else {
                    window.plan(pos, requested, item.size, self.limit)
                };
                let get = |start, bytes: &mut [u8]| {
                    let source = self.move_source(path)?;
                    let source = self.relative(source.as_deref().unwrap_or(path))?;
                    // A seek to the end is not a nearly finished download.
                    let partial = window.download.partial(offset);
                    let _transfer =
                        self.live
                            .start(self.relative(path)?, false, item.size, start, partial);
                    fetch(source, start, bytes)?;
                    window.download.retrieved(start, bytes.len());
                    Ok(())
                };
                window.current = Some(self.extent(get, path, item, pos, planned)?);
            }
            let e = window.current.as_ref().unwrap();
            let len = (count - done).min((e.end() - pos) as usize);
            e.read(&mut dest[done..done + len], pos - e.start)?;
            if matches!(&e.data, RangeData::Memory(p) if p.budget.is_none()) {
                window.current = None;
            }
            done += len;
        }
        Ok(count)
    }

    pub fn start_edit(&self, path: &str) -> Result<()> {
        self.flush_time_for(path)?;
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        if tx
            .prepare_cached("SELECT 1 FROM pending_times WHERE path=?")?
            .exists([path])?
        {
            let entry = Self::get(&tx, path)?.context("Missing edited file")?;
            Self::supersede_time(&tx, path, entry.version.as_ref())?;
        }
        let n = tx.execute(
            "UPDATE files SET state='editing' WHERE path=? AND pinned=1 AND state IN ('clean','editing')",
            [path],
        )?;
        if n != 1 {
            bail!(error(libc::EBUSY));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn interrupt(&self, path: &str) -> Result<()> {
        self.mark(path, "interrupted")
    }

    fn mark(&self, path: &str, state: &str) -> Result<()> {
        let n = self
            .db
            .lock()
            .execute("UPDATE files SET state=? WHERE path=?", [state, path])?;
        ensure!(n == 1, "Missing cache record");
        Ok(())
    }

    pub fn upload(&self, drive: &dyn Drive, path: &str) -> Result<Item> {
        let item = self.transfer(drive, path)?;
        self.commit_upload(path, &item)?;
        Ok(item)
    }

    pub(crate) fn transfer(&self, drive: &dyn Drive, path: &str) -> Result<Item> {
        self.transfer_with(drive, path, |send| send())
    }

    pub(crate) fn transfer_with(
        &self,
        drive: &dyn Drive,
        path: &str,
        request: impl FnOnce(&mut dyn FnMut() -> Result<Item>) -> Result<Item>,
    ) -> Result<Item> {
        let relative = self.relative(path)?;
        self.require_parent(path)?;
        let entry = Self::get(&self.db.lock(), path)?.context("Missing upload")?;
        ensure!(
            entry.queued() || matches!(entry.state.as_str(), "editing" | "pending"),
            "Not eligible for upload"
        );
        let blob = self.blobs.join(&entry.blob);
        let file = File::open(&blob)?;
        file.sync_all()?;
        let parent_id = Self::creation_parent(&self.db.lock(), path)?;
        // A resumed lock retry may have created its session against a
        // metadata-only eTag change. Recover that base only when the exact
        // saved session is required. Manual sync still checks the original.
        let resume_only = entry.state == "pending" && crate::writeback::queue_retry();
        let locked = if entry.state == "locked" || resume_only {
            Self::locked_content(&self.db.lock(), &entry)?
        } else {
            None
        };
        self.mark(path, "pending")?;
        if crate::writeback::queue_retry()
            && entry.version.is_none()
            && split(relative).0 != "/"
            && parent_id.is_none()
        {
            bail!("Cannot confirm the original parent folder; check status");
        }
        event!("upload pending");
        let _transfer = self.live.start(
            relative,
            true,
            file.metadata().map_or(0, |m| m.len()),
            0,
            false,
        );
        let item = match request(&mut || {
            drive.upload_revision(
                relative,
                entry.version.as_ref(),
                &blob,
                parent_id.as_deref(),
                locked.as_ref(),
                resume_only,
            )
        }) {
            Ok(item) => item,
            Err(err) => {
                let code = err
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error);
                if entry.queued() && err.is::<crate::drive::UploadDeferred>() {
                    // Legacy or uncached creations may lack an observed
                    // folder ID. Never automatically replay one by path.
                    if entry.version.is_none() && split(relative).0 != "/" && parent_id.is_none() {
                        // Keep the delay for the mount-wide pause. A timer
                        // cannot claim this file while it remains pending.
                        return Err(
                            err.context("Cannot confirm the original parent folder; check status")
                        );
                    }
                    // Restore only an already acknowledged revision. A
                    // manual retry of an uncertain commit stays pending.
                    self.mark(path, &entry.state)?;
                } else if err.is::<crate::drive::UploadLocked>() {
                    // A locked destination lookup says nothing about a
                    // previous commit. Keep every automatic retry resume-only.
                    if resume_only {
                        return Err(err);
                    }
                    // Preserve the original version and the last acknowledged
                    // blob. A new save can still use a private working copy.
                    let mut db = self.db.lock();
                    let tx = db.transaction()?;
                    ensure!(
                        tx.execute("UPDATE files SET state='locked' WHERE path=?", [path])? == 1,
                        "Missing upload"
                    );
                    // A second lock during the initial GET has no new proof.
                    // Retain the verified base across saves and remounts.
                    if let (Some(v), Some(content)) = (
                        entry.version.as_ref(),
                        err.downcast_ref::<crate::drive::UploadContent>()
                            .or(locked.as_ref()),
                    ) {
                        tx.execute(
                            "INSERT OR REPLACE INTO locked_content VALUES (?,?,?,?,?)",
                            params![path, v.id, v.etag, content.tag, content.size],
                        )?;
                    } else {
                        tx.execute("DELETE FROM locked_content WHERE path=?", [path])?;
                    }
                    tx.commit()?;
                    drop(db);
                    event!("upload locked; edit retained");
                    drive.cleanup_locked_upload(&err);
                } else if matches!(code, Some(libc::ESTALE | libc::EEXIST)) {
                    if err.is::<crate::drive::UploadParentChanged>() {
                        let mut db = self.db.lock();
                        let tx = db.transaction()?;
                        let n =
                            tx.execute("UPDATE files SET state='conflict' WHERE path=?", [path])?;
                        ensure!(n == 1, "Missing cache record");
                        tx.execute(
                            "INSERT OR REPLACE INTO upload_parent_conflicts VALUES(?)",
                            [path],
                        )?;
                        tx.commit()?;
                    } else {
                        self.mark(path, "conflict")?;
                    }
                    event!("upload conflict; edit retained");
                    return Err(err.context(
                        "Upload conflict. Local copy kept. Review the destination in Sync status",
                    ));
                } else {
                    event!("upload failed; edit retained");
                }
                return Err(err);
            }
        };
        ensure!(item.size == file.metadata()?.len(), "Upload size mismatch");
        Ok(item)
    }

    pub(crate) fn commit_upload(&self, path: &str, item: &Item) -> Result<()> {
        self.publish_upload(path, item, false)
    }

    pub(crate) fn publish_upload(&self, path: &str, item: &Item, open: bool) -> Result<()> {
        self.publish_transfer(path, item, open, false)
    }

    pub(crate) fn publish_transfer(
        &self,
        path: &str,
        item: &Item,
        open: bool,
        replaced: bool,
    ) -> Result<()> {
        let v = item.version.as_ref().context("Missing new version")?;
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        if replaced {
            // The returned version belongs to the previous contents. Use
            // it as the next conditional base, leaving local size intact.
            ensure!(
                tx.execute(
                    "UPDATE files SET state='queued',id=?,etag=? WHERE path=? AND state='pending'",
                    params![v.id, v.etag, path]
                )? == 1,
                "Missing replacement upload"
            );
        } else {
            tx.execute(
                "UPDATE files SET state='clean',id=?,etag=?,size=?,touched=?,pinned=max(pinned,?)
                 WHERE path=?",
                params![v.id, v.etag, i64::try_from(item.size)?, now(), open, path],
            )?;
        }
        Self::store_member(&tx, path, item)?;
        tx.commit()?;
        self.completed_size(&db, "upload", path, None, Some(item.size));
        event!("upload committed");
        Ok(())
    }

    pub fn rescue(&self, path: &str, destination: &Path) -> Result<()> {
        let mut db = self.db.lock();
        let absolute = scope::absolute(&scope::selected(&db)?, path)?;
        let path = absolute.as_str();
        let e = Self::get(&db, path)?.context("Unknown file")?;
        let move_source = if e.state == "clean" {
            let (source, bytes): (String, Vec<u8>) = db
                .query_row(
                    "SELECT source,item FROM pending_moves WHERE path=? AND state='conflict'",
                    [path],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .context("Expected an unsynced file")?;
            let item: Item = serde_json::from_slice(&bytes)?;
            ensure!(
                item.version == e.version
                    && self.blobs.join(&e.blob).metadata()?.len() == item.size,
                "No complete copy of this move is cached"
            );
            Some(source)
        } else {
            None
        };
        ensure!(
            destination.file_name().is_some(),
            "Expected an unsynced file and a destination"
        );
        let blob = self.blobs.join(e.blob);
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut out = NamedTempFile::new_in(parent)?;
        io::copy(&mut File::open(&blob)?, &mut out)?;
        out.as_file().sync_all()?;
        out.persist_noclobber(destination)?;
        File::open(parent)?.sync_all()?;
        // Removing the journal overlay exposes the underlying remote name.
        // It may have changed since the last listing, especially on conflict.
        let tx = db.transaction()?;
        if let Some(source) = move_source {
            tx.execute("DELETE FROM pending_moves WHERE path=?", [path])?;
            tx.execute(
                "UPDATE directories SET checked=-2 WHERE path IN (?,?)",
                params![split(&source).0, split(path).0],
            )?;
        }
        tx.execute(
            "UPDATE directories SET checked=-1 WHERE path=? AND checked>=0",
            [split(path).0],
        )?;
        tx.execute(
            "UPDATE pins SET complete=0 WHERE path='/' OR path=?1 OR instr(?1,path||'/')=1",
            [path],
        )?;
        tx.execute("DELETE FROM files WHERE path=?", [path])?;
        tx.commit()?;
        fs::remove_file(blob)?;
        Ok(())
    }

    pub fn release(&self, path: &str) -> Result<()> {
        self.release_handle(path)?;
        self.evict()
    }

    pub(crate) fn release_handle(&self, path: &str) -> Result<()> {
        if !self
            .lookup
            .lock()
            .prepare_cached("SELECT 1 FROM files WHERE path=? AND pinned=1")?
            .exists([path])?
        {
            return Ok(());
        }
        let _db = self.db.lock();
        self.bookkeeping.lock().execute(
            "UPDATE files SET pinned=0 WHERE path=? AND pinned=1",
            [path],
        )?;
        Ok(())
    }

    pub(crate) fn disposable_bytes(&self) -> Result<u64> {
        Self::disposable_bytes_in(&self.db.lock())
    }

    fn disposable_bytes_in(db: &Connection) -> Result<u64> {
        let total: i64 = db.query_row(
            "SELECT (SELECT coalesce(sum(size),0) FROM disposable_files)
                  + (SELECT coalesce(sum(size),0) FROM disposable_ranges)",
            [],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(total)?)
    }

    // Every last close checks the budget. When even the protected copies
    // fit, skip joining every cached file against pin and move metadata.
    // Only the exact disposable count may trigger eviction.
    fn excess_bytes(&self, staged: u64) -> Result<u64> {
        let db = self.lookup.lock();
        let (files, ranges): (i64, i64) = db
            .prepare_cached(
                "SELECT (SELECT coalesce(sum(size),0) FROM files WHERE state='clean' AND pinned=0),
                        (SELECT coalesce(sum(size),0) FROM ranges)",
            )?
            .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if u64::try_from(files)?
            .saturating_add(u64::try_from(ranges)?)
            .saturating_add(staged)
            <= self.limit
        {
            return Ok(0);
        }
        Ok(Self::disposable_bytes_in(&db)?
            .saturating_add(staged)
            .saturating_sub(self.limit))
    }

    pub fn evict(&self) -> Result<()> {
        self.evict_after_update(false)
    }

    // Publication releases the staging budget before eviction to avoid
    // counting the installed file twice. Keep open ranges protected even
    // if their reader arrived between admission and publication.
    pub(crate) fn evict_after_update(&self, published: bool) -> Result<()> {
        let _eviction = self.capacity.eviction.lock();
        let pressure = self.pressure()?;
        let staged = self.staged_updates.load(Relaxed);
        let protect = published || staged > 0;
        if self.limit == i64::MAX as u64 {
            return self.remove_batch(pressure, true, protect).map(drop);
        }
        let mut excess = self.excess_bytes(staged)?;
        if excess > 0 {
            while excess > 0 {
                let Some(removed) = self.remove_batch(excess, false, protect)? else {
                    break;
                };
                excess = excess.saturating_sub(removed);
            }
            Ok(())
        } else {
            self.remove_batch(pressure, true, protect).map(drop)
        }
    }

    pub(crate) fn relieve_pressure(&self) -> Result<()> {
        let Some(_eviction) = self.capacity.eviction.try_lock() else {
            return Ok(());
        };
        self.remove_batch(
            self.pressure()?,
            true,
            self.staged_updates.load(Relaxed) > 0,
        )
        .map(drop)
    }

    fn remove_batch(&self, mut bytes: u64, physical: bool, protect: bool) -> Result<Option<u64>> {
        let mut removed = 0u64;
        if bytes == 0 {
            return Ok(None);
        }
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        // Pressure can arrive after a refresh has staged its replacement.
        // Until publication, don't charge that space to an open snapshot.
        let protected = if protect {
            self.range_readers.0.lock().clone()
        } else {
            HashMap::new()
        };
        let victims = tx
            .prepare(
                "SELECT blob,size,partial,id FROM (
                   SELECT blob,size,touched,0 AS partial,NULL AS id FROM disposable_files
                   UNION ALL SELECT blob,size,touched,1,id FROM disposable_ranges
                 ) ORDER BY touched LIMIT ?",
            )?
            .query_map([if protected.is_empty() { 32 } else { -1 }], |r| {
                if !protected.is_empty()
                    && r.get::<_, Option<String>>(3)?
                        .is_some_and(|id| protected.contains_key(&id))
                {
                    return Ok(None);
                }
                Ok(Some((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, bool>(2)?,
                )))
            })?
            .filter_map(Result::transpose)
            .take(32)
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if victims.is_empty() {
            return Ok(None);
        }
        let mut remove = Vec::new();
        for (blob, size, partial) in victims {
            ensure!(crate::drive::valid_name(&blob), "Invalid cache blob");
            let sql = if partial {
                "DELETE FROM ranges WHERE blob=?"
            } else {
                "DELETE FROM files WHERE blob=?"
            };
            tx.execute(sql, [&blob])?;
            tx.execute("INSERT OR REPLACE INTO evicted_blobs VALUES(?)", [&blob])?;
            let size = u64::try_from(size)?;
            remove.push((blob, size));
            removed = removed.saturating_add(size);
            // Estimate allocated blocks for pressure; fixed limits count
            // logical bytes. Admission always checks statvfs again.
            bytes = bytes.saturating_sub(if physical {
                size.div_ceil(4096) * 4096
            } else {
                size
            });
            if bytes == 0 {
                break;
            }
        }
        tx.commit()?;
        drop(db);
        let mut failure = None;
        let mut deleted = Vec::new();
        for (blob, size) in remove {
            if let Err(err) = fs::remove_file(self.blobs.join(&blob))
                && err.kind() != io::ErrorKind::NotFound
            {
                failure = Some(err);
                continue;
            }
            #[cfg(test)]
            if let Some((total, free)) = self.capacity.simulated.lock().as_mut()
                && self.capacity.held_blob.lock().as_ref() != Some(&blob)
            {
                *free = free.saturating_add(size.div_ceil(4096) * 4096).min(*total);
            }
            event!("cache evicted bytes={size}");
            deleted.push(blob);
        }
        if !deleted.is_empty() {
            self.finish_evictions(deleted)?;
        }
        if let Some(err) = failure {
            return Err(err.into());
        }
        Ok(Some(removed))
    }

    fn finish_evictions(&self, deleted: impl IntoIterator<Item = String>) -> Result<()> {
        File::open(&self.blobs)?.sync_all()?;
        let mut db = self.db.lock();
        let tx = db.transaction()?;
        for blob in deleted {
            tx.execute("DELETE FROM evicted_blobs WHERE blob=?", [blob])?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::Local;

    #[test]
    fn install_retries_failed_range_cleanup_on_reopen() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("a"), b"contents")?;
        let item = &drive.list("/")?["a"];
        let cache = Cache::open(&state, 1 << 20)?;
        cache.bind(&drive)?;
        cache.read_range(&drive, "/a", item, &mut Window::default(), 0, &mut [0; 4])?;
        let blob: String =
            cache
                .db
                .lock()
                .query_row("SELECT blob FROM ranges WHERE path='/a'", [], |r| r.get(0))?;
        let path = cache.blobs.join(&blob);
        // Make unlink fail even when the test runs as root.
        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        let staged = cache.stage(&drive, "/a", Some(item), false)?;
        cache.install("/a", Some(item), false, staged)?;
        assert!(
            cache
                .db
                .lock()
                .prepare("SELECT 1 FROM evicted_blobs WHERE blob=?")?
                .exists([&blob])?
        );
        drop(cache);
        fs::remove_dir(&path)?;
        fs::write(&path, b"obsolete")?;
        let cache = Cache::open(&state, 1 << 20)?;
        assert!(!path.exists());
        assert!(
            !cache
                .db
                .lock()
                .prepare("SELECT 1 FROM evicted_blobs")?
                .exists([])?
        );
        assert!(cache.cached("/a", Some(item), false)?.is_some());
        Ok(())
    }

    #[test]
    fn directory_and_range_probes_use_committed_state_during_a_write() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let cache = Cache::open(&tmp.path().join("state"), 1024)?;
        cache.bind(&drive)?;
        let edit = cache.acquire(&drive, "/note", None, true, true)?;
        edit.write_all_at(b"saved", 0)?;
        cache.enqueue("/note", &edit, None)?;
        cache.release("/note")?;

        // Hold the writer through an uncommitted state transition. Release
        // it on timeout too, so a regression fails instead of hanging.
        std::thread::scope(|scope| -> Result<()> {
            let mut db = cache.db.lock();
            let tx = db.transaction()?;
            tx.execute("UPDATE files SET state='clean' WHERE path='/note'", [])?;
            let (send, recv) = std::sync::mpsc::channel();
            let cache = &cache;
            let probe = scope.spawn(move || -> Result<()> {
                let mut entries = Listing::new();
                cache.overlay("/", &mut entries)?;
                assert_eq!(entries["note"].size, 5);
                assert!(cache.queued("/note")?.is_some());
                let file = cache.open_reader("/note", entries.get("note"))?.unwrap();
                let mut buf = [0; 5];
                file.read_exact_at(&mut buf, 0)?;
                assert_eq!(&buf, b"saved");
                cache.release_handle("/note")?;
                assert!(cache.cached("/range", None, false)?.is_none());
                cache.release_handle("/range")?;
                assert_eq!(cache.excess_bytes(0)?, 0);
                send.send(())?;
                Ok(())
            });
            let done = recv.recv_timeout(std::time::Duration::from_secs(3));
            tx.rollback()?;
            drop(db);
            probe.join().unwrap()?;
            done?;
            Ok(())
        })
    }

    #[test]
    fn cached_reads_protect_open_files_without_syncing_the_save_journal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("note"), b"saved")?;
        let state = tmp.path().join("state");
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        let item = &drive.list("/")?["note"];
        drop(cache.acquire(&drive, "/note", Some(item), false, false)?);
        cache.release_handle("/note")?;
        let changes = cache.db.lock().total_changes();
        let reader = cache.cached("/note", Some(item), false)?.unwrap();
        cache.evict()?;
        assert_eq!(cache.disposable_bytes()?, 0);
        assert_eq!(reader.metadata()?.len(), 5);
        drop(reader);
        cache.release_handle("/note")?;
        assert_eq!(cache.disposable_bytes()?, 5);
        assert_eq!(cache.db.lock().total_changes(), changes);
        let sync =
            |db: &Connection| db.pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0));
        assert_eq!(sync(&cache.db.lock())?, 2);
        assert_eq!(sync(&cache.bookkeeping.lock())?, 1);
        cache.evict()?;
        assert!(cache.cached("/note", Some(item), false)?.is_none());
        Ok(())
    }

    #[test]
    fn lock_recreation_preserves_version_and_never_cancels_claimed_deletes() -> Result<()> {
        for claimed in [false, true] {
            let tmp = tempfile::tempdir()?;
            let drive = Local(tmp.path().join("remote"));
            fs::create_dir(&drive.0)?;
            let path = "/.~lock.copy.xlsx#";
            let remote = drive.0.join(&path[1..]);
            fs::write(&remote, b"original")?;
            let cache = Cache::open(&tmp.path().join("state"), 0)?;
            cache.bind(&drive)?;
            let item = &drive.list("/")?[&path[1..]];
            let version = item.version.as_ref().unwrap();
            cache.queue_delete(path, false, version)?;
            let staged = cache.stage_for(&drive, path, None, true, true)?;
            if claimed {
                let job = cache.claim_delete(path)?.unwrap();
                let err = cache.recreate_lock(path, staged).unwrap_err();
                assert_eq!(
                    err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
                    Some(libc::EBUSY)
                );
                assert_eq!(cache.pending_deletes()?[0].state, "deleting");
                assert_eq!(&job.version, version);
                assert!(cache.pending()?.is_empty());
            } else {
                let file = cache.recreate_lock(path, staged)?;
                file.write_all_at(b"new", 0)?;
                cache.enqueue(path, &file, None)?;
                cache.release(path)?;
                assert!(cache.pending_deletes()?.is_empty());
                assert_eq!(cache.queued(path)?.unwrap().version.as_ref(), Some(version));
                cache.upload(&drive, path)?;
                assert_eq!(fs::read(remote)?, b"new");
            }
        }
        Ok(())
    }

    #[test]
    fn restart_keeps_only_the_committed_revision_after_rollback() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("edit"), b"original")?;
        let item = &drive.list("/")?["edit"];
        {
            let cache = Cache::open(&state, 0)?;
            cache.bind(&drive)?;
            let file = cache.acquire(&drive, "/edit", Some(item), true, true)?;
            file.write_all_at(b"first", 0)?;
            cache.enqueue("/edit", &file, None)?;
            cache.mark("/edit", "locked")?;
            let replace = |bytes: &[u8]| -> Result<()> {
                let (file, working) = cache.working_copy("/edit", true)?.unwrap();
                file.write_all_at(bytes, 0)?;
                cache.enqueue("/edit", &file, Some(working))
            };
            replace(b"acknowledged")?;
            // Abort after changing the pointer but before committing it.
            cache.db.lock().execute_batch(
                "CREATE TEMP TRIGGER reject_cleanup BEFORE INSERT ON evicted_blobs
                 BEGIN SELECT RAISE(ABORT,'rollback'); END;",
            )?;
            assert!(replace(b"rejected").is_err());
            assert_eq!(cache.blobs.read_dir()?.count(), 1);
            // Simulate a crash while writing the next revision.
            let (file, working) = cache.working_copy("/edit", true)?.unwrap();
            file.write_all_at(b"unfinished", 0)?;
            working.keep()?;
        }
        let cache = Cache::open(&state, 0)?;
        let saved = cache.queued("/edit")?.unwrap();
        assert_eq!(saved.state, "locked");
        assert_eq!(saved.version, item.version);
        assert_eq!(fs::read(cache.blobs.join(saved.blob))?, b"acknowledged");
        assert_eq!(cache.blobs.read_dir()?.count(), 1);
        Ok(())
    }

    #[test]
    fn interrupted_upload_replacement_recovers_latest_bytes_as_pending() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        {
            let cache = Cache::open(&state, 0)?;
            cache.bind(&drive)?;
            for (path, text) in [("/index", "first"), ("/index.lock", "latest")] {
                let file = cache.acquire(&drive, path, None, true, true)?;
                file.write_all_at(text.as_bytes(), 0)?;
                cache.enqueue(path, &file, None)?;
                cache.release(path)?;
            }
            cache.mark("/index", "pending")?;
            let old = cache.replace_upload("/index.lock", "/index")?.unwrap();
            assert_eq!(fs::read(cache.blobs.join(old))?, b"first");
            // Stop before the reply or cleanup of the in-flight revision.
        }
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        let entries = cache.pending()?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "/index");
        assert_eq!(entries[0].state, "pending");
        assert_eq!(cache.blobs.read_dir()?.count(), 1);
        let rescued = tmp.path().join("rescued");
        cache.rescue("/index", &rescued)?;
        assert_eq!(fs::read(rescued)?, b"latest");
        Ok(())
    }

    #[test]
    fn interrupted_editor_replacement_keeps_both_queued_saves_after_restart() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        let remote = drive.0.join("notes");
        fs::write(&remote, b"original")?;
        let item = &drive.list("/")?["notes"];
        let saves = [("/notes", "first save"), ("/.save.tmp", "second save")];
        {
            let cache = Cache::open(&state, 0)?;
            cache.bind(&drive)?;
            let listing = drive.list("/")?;
            for (path, text) in saves {
                let file = cache.acquire(&drive, path, listing.get(&path[1..]), true, true)?;
                file.write_all_at(text.as_bytes(), 0)?;
                cache.enqueue(path, &file, None)?;
                cache.release(path)?;
            }
            // Fail after deleting the destination and moving the temporary row.
            cache.db.lock().execute_batch(
                "CREATE TEMP TRIGGER interrupt_save AFTER UPDATE OF path ON files
                 WHEN OLD.path='/.save.tmp' AND NEW.path='/notes'
                 BEGIN SELECT RAISE(ABORT,'interrupted replacement'); END;",
            )?;
            let err = cache
                .retarget("/.save.tmp", "/notes", item.version.as_ref())
                .unwrap_err();
            assert!(err.to_string().contains("interrupted replacement"), "{err}");
        }
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        assert_eq!(cache.pending()?.len(), 2);
        assert_eq!(cache.queued("/notes")?.unwrap().version, item.version);
        assert!(cache.queued("/.save.tmp")?.unwrap().version.is_none());
        for (path, text) in saves {
            let rescued = tmp.path().join(&path[1..]);
            cache.rescue(path, &rescued)?;
            assert_eq!(fs::read(rescued)?, text.as_bytes());
        }
        assert!(cache.pending()?.is_empty());
        assert_eq!(fs::read(remote)?, b"original");
        assert_eq!(drive.list("/")?.len(), 1);
        Ok(())
    }

    #[test]
    fn restart_after_remote_commit_preserves_both_versions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("existing"), b"original")?;
        {
            let cache = Cache::open(&state, 0)?;
            cache.bind(&drive)?;
            let listing = drive.list("/")?;
            for name in ["new", "existing"] {
                let path = format!("/{name}");
                let file = cache.acquire(&drive, &path, listing.get(name), true, true)?;
                file.write_all_at(b"my save", 0)?;
                drop(file);
                // Stop between the remote commit and the SQLite clean mark.
                cache.transfer(&drive, &path)?;
                assert_eq!(fs::read(drive.0.join(name))?, b"my save");
            }
        }
        fs::write(drive.0.join("existing"), b"another edit")?;
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        let entries = cache.pending()?;
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.state == "pending"));
        for name in ["new", "existing"] {
            let path = format!("/{name}");
            assert!(cache.upload(&drive, &path).is_err());
            let entries = cache.pending()?;
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.path == path && entry.state == "conflict")
            );
            cache.evict()?;
            let saved = tmp.path().join(name);
            cache.rescue(&path, &saved)?;
            assert_eq!(fs::read(saved)?, b"my save");
        }
        assert_eq!(fs::read(drive.0.join("existing"))?, b"another edit");
        assert_eq!(fs::read(drive.0.join("new"))?, b"my save");
        assert_eq!(drive.list("/")?.len(), 2);
        assert!(cache.pending()?.is_empty());
        Ok(())
    }

    #[test]
    fn local_overwrite_keeps_the_edit_on_wrong_blob_short_download_or_rollback() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let drive = Local(tmp.path().join("remote"));
        fs::create_dir(&drive.0)?;
        fs::write(drive.0.join("a"), b"online")?;
        let cache = Cache::open(&tmp.path().join("state"), 1024)?;
        cache.bind(&drive)?;
        let listing = drive.list("/")?;
        cache.store_directory("/", &listing)?;
        let item = &listing["a"];
        let file = cache.acquire(&drive, "/a", Some(item), true, true)?;
        file.write_all_at(b"unsynced", 0)?;
        drop(file);
        cache.release("/a")?;
        cache.mark("/a", "conflict")?;
        let old = &cache.pending()?[0].blob;
        let stage = || cache.stage(&drive, "/a", Some(item), false);
        assert!(
            cache
                .replace_conflict("/a", "different", item, stage()?)
                .is_err()
        );
        let short = stage()?;
        short.as_file().set_len(2)?;
        assert!(cache.replace_conflict("/a", old, item, short).is_err());
        cache.db.lock().execute_batch(
            "CREATE TRIGGER reject_snapshot BEFORE UPDATE ON directories
             BEGIN SELECT RAISE(ABORT,'snapshot failed'); END;",
        )?;
        assert!(cache.replace_conflict("/a", old, item, stage()?).is_err());
        assert_eq!(cache.pending()?[0].state, "conflict");
        assert_eq!(fs::read(cache.blobs.join(old))?, b"unsynced");
        assert_eq!(cache.blobs.read_dir()?.count(), 1);
        cache
            .db
            .lock()
            .execute_batch("DROP TRIGGER reject_snapshot")?;
        let downloads = || {
            cache.db.lock().query_row(
                "SELECT count(*) FROM sync_history WHERE operation='download'",
                [],
                |row| row.get::<_, i64>(0),
            )
        };
        assert_eq!(downloads()?, 0);
        cache.replace_conflict("/a", old, item, stage()?)?;
        assert_eq!(downloads()?, 1);
        assert!(cache.pending()?.is_empty());
        assert!(!cache.blobs.join(old).exists());
        assert_eq!(cache.blobs.read_dir()?.count(), 1);
        Ok(())
    }
}
