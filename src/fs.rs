use crate::cache::{Cache, Window};
use crate::drive::Local;
use crate::drive::{Drive, Item, Listing, Replacement, error, split, valid_name};
use crate::local_only::{Overlay, Rules};
use crate::logging::foreground::{TimedMutex, measure, request};
use crate::writeback::{OfficeLock, WriteBack};
use anyhow::{Context, Result, bail, ensure};
use fuser::*;
use parking_lot::{Condvar, Mutex, MutexGuard, RwLock};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

pub(crate) mod actions;
mod browse;
mod cancelled;
#[cfg(test)]
mod capacity_tests;
mod conflicts;
#[cfg(test)]
mod office_lock_tests;
mod onlyoffice;
mod reads;
#[cfg(test)]
mod reconnect_tests;
pub(crate) mod shared;
mod thumbnails;
#[cfg(test)]
mod upload_race_tests;

const TTL: Duration = Duration::from_secs(1);
pub const DEFAULT_CACHE_REFRESH_MIB: u32 = 5;
const DIRECT: FopenFlags = FopenFlags::FOPEN_DIRECT_IO;

// A refresh only suspects stale names. INVAL_ENTRY can detach a live
// working directory even when the name still resolves to the same inode.
// Older kernels without EXPIRE_ONLY fall back to the short lookup TTL.
fn refresh_entry(notify: &Notifier, parent: INodeNo, name: &str, ino: INodeNo) {
    let _ = notify.expire_entry(parent, OsStr::new(name));
    let _ = notify.inval_inode(ino, -1, 0);
}

pub(crate) fn office_lock(path: &str) -> bool {
    split(path)
        .1
        .strip_prefix(".~lock.")
        .and_then(|s| s.strip_suffix('#'))
        .is_some_and(|s| !s.is_empty())
}

#[test]
fn dirty_writer_retries_at_next_commit_after_timer_expires() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    std::fs::create_dir(&drive.0)?;
    let remote = drive.0.join("document");
    std::fs::write(&remote, b"original")?;
    let state = tmp.path().join("state");
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&state, 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let node = mount.index.lock().register("/document".into());
    let writer = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), false)?;
    let uploads = mount.uploads.as_ref().unwrap();
    {
        let mut guard = node.live.lock();
        mount.commit(&node, &mut guard)?;
        mount.modify(&node, guard.as_mut().unwrap(), false, Some(5), |file| {
            file.write_all_at(b"saved", 0)
        })?;
    }
    // Force expiry without waiting a minute. No partial upload is allowed.
    uploads.wait_for_folder("/document");
    assert_eq!(std::fs::read(&remote)?, b"original");
    {
        let mut guard = node.live.lock();
        assert!(guard.as_ref().unwrap().upload_deferred);
        mount.commit(&node, &mut guard)?;
    }
    let start = Instant::now();
    while std::fs::read(&remote)? != b"saved" {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "expired batch was delayed again"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    mount.finish(&node, writer, true)
}

#[test]
fn recreated_office_lock_respects_retry_after() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    std::fs::create_dir(&drive.0)?;
    let path = "/.~lock.copy.xlsx#";
    std::fs::write(drive.0.join(&path[1..]), b"original")?;
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let uploads = mount.uploads.as_ref().unwrap();
    let node = mount.index.lock().register(path.into());
    let writer = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), false)?;
    mount.finish(&node, writer, true)?;
    mount
        .cache
        .db
        .lock()
        .execute("UPDATE files SET state='locked' WHERE path=?", [path])?;
    uploads.foreground_locked(path, Duration::from_secs(180));
    let deadline = uploads.deadline(path);
    mount.unlink_file(&node)?;
    let new = mount.index.lock().register(path.into());
    let writer = mount.begin(&new, OpenFlags(libc::O_RDWR), true)?;
    mount.finish(&new, writer, true)?;
    assert_eq!(uploads.deadline(path), deadline);
    let rename = mount.change_name(
        Some((INodeNo(1), OsStr::new(&path[1..]), RenameFlags::empty())),
        INodeNo(1),
        OsStr::new("renamed"),
    );
    assert_eq!(errno(rename.unwrap_err()), Errno::EBUSY);
    assert_eq!(
        std::fs::read(tmp.path().join("remote").join(&path[1..]))?,
        b"original"
    );
    Ok(())
}
const WRITER: FileHandle = FileHandle(1);
// Outside the index so a later real file or directory gets its own inode.
const TRASH_MARKER: INodeNo = INodeNo(u64::MAX - 1);
const TRACKER_MARKER: INodeNo = INodeNo(u64::MAX - 2);
const TRACKER_NAME: &str = ".trackerignore";
struct DirectoryPage {
    entries: Vec<(String, INodeNo, FileType)>,
    owner_revision: Option<u64>,
}

enum Contents {
    Ranged(Item, Window),
    Complete(Arc<File>),
}

// A reader opening during a refresh can take its verified download. The
// refresh releases this lock before reacquiring namespace or live locks.
struct PinFetch {
    path: String,
    item: Item,
    staged: Mutex<Option<tempfile::NamedTempFile>>,
    // Readers can outlive the staging reservation, including on failure.
    optional_refresh: Option<Arc<actions::PinQueue>>,
    budget: Mutex<Option<Arc<AtomicU64>>>,
    failure: Mutex<Option<FetchFailure>>,
}

impl PinFetch {
    fn stage_checked(
        &self,
        cache: &Cache,
        drive: &dyn Drive,
        admission: crate::cache::Admission,
        wanted: &dyn Fn() -> Result<()>,
    ) -> Result<tempfile::NamedTempFile> {
        cache
            .stage_checked(
                drive,
                &self.path,
                Some(&self.item),
                false,
                admission,
                wanted,
            )
            .inspect_err(|err| {
                if err
                    .downcast_ref::<std::io::Error>()
                    .and_then(std::io::Error::raw_os_error)
                    == Some(libc::ECANCELED)
                {
                    *self.failure.lock() = Some(FetchFailure::Cancelled);
                }
            })
    }
}

#[derive(Clone, Copy)]
enum FetchFailure {
    Cancelled,
    Space,
    Throttled(Instant),
}

impl PinFetch {
    fn stage_failed(&self, err: &anyhow::Error) {
        self.release_budget();
        if Cache::allocation_failed(err) || err.is::<crate::cache::DownloadLimit>() {
            *self.failure.lock() = Some(FetchFailure::Space);
        } else if let Some(delay) = err.downcast_ref::<crate::drive::RetryAfter>() {
            *self.failure.lock() = Instant::now()
                .checked_add(delay.0)
                .map(FetchFailure::Throttled);
        }
    }

    fn release_budget(&self) {
        if let Some(budget) = self.budget.lock().take() {
            budget.fetch_sub(self.item.size, Ordering::Relaxed);
        }
    }
}

impl Drop for PinFetch {
    fn drop(&mut self) {
        self.release_budget();
    }
}

impl crate::cache::DiscardUpdate for PinFetch {
    fn discard(&self) -> Option<u64> {
        // Only completed optional transfers enter the registry. Compete
        // with publication for ownership of the file, never a live inode.
        let mut slot = self.staged.lock();
        let tmp = slot.take()?;
        *self.failure.lock() = Some(FetchFailure::Space);
        drop(tmp);
        self.release_budget();
        Some(self.item.size)
    }
}

struct ReadWatch {
    version: crate::drive::Version,
    size: u64,
    delivered: crate::cache::Ranges,
    completed: Option<Instant>,
    _ranged: Option<crate::cache::RangeReader>,
}

impl ReadWatch {
    fn record(&mut self, offset: u64, count: usize) {
        self.delivered.insert(offset, count);
        if self.delivered.complete(self.size) {
            self.completed = Some(Instant::now());
            self.delivered = Default::default();
        }
    }
}

#[test]
fn read_watch_renews_only_on_another_complete_pass() {
    let mut watch = ReadWatch {
        version: crate::drive::Version {
            id: "a".into(),
            etag: "1".into(),
        },
        size: 8,
        delivered: Default::default(),
        completed: None,
        _ranged: None,
    };
    watch.record(0, 8);
    assert!(watch.completed.is_some());
    let old = Instant::now() - Duration::from_secs(601);
    watch.completed = Some(old);
    watch.record(4, 4);
    assert_eq!(watch.completed, Some(old));
    watch.record(0, 4);
    assert!(watch.completed.unwrap() > old);
}

// We share one cached file among all readers and allow one writer per inode.
// FUSE supplies the inode on every call, so the handle only needs the access mode.
struct Live {
    // End of consecutive successful writes starting at offset zero.
    rewritten: Option<u64>,
    last_save: Option<Instant>,
    native: bool,
    contents: Contents,
    check_pin: bool,
    retry_until: Option<Instant>,
    refresh: Option<Arc<PinFetch>>,
    watch: Option<ReadWatch>,
    // Keep a verified newer revision separate from the shared open inode.
    next_copy: Option<Arc<PinFetch>>,
    refresh_on_close: bool,
    installed_update: bool,
    refs: usize,
    writer: bool,
    dirty: bool,
    failed: bool,
    // Only a failed background upload can be resumed by conflict review.
    upload_failed: bool,
    upload_deferred: bool,
    // Keep the acknowledged descriptor until the replacement commits so
    // rollback needs no allocation or reopen under disk pressure.
    working: Option<(tempfile::TempPath, Arc<File>)>,
}

#[derive(Default)]
enum UploadSlot {
    #[default]
    Idle,
    Sending,
    Edited(String),
    Replaced(String),
}

struct Node {
    ino: INodeNo,
    path: String,
    unlinked: bool,
    // Acquire before live for mutations and background uploads. Readers
    // can then inspect the file during fsync and content transfer.
    writer: Arc<TimedMutex<()>>,
    upload: Arc<Mutex<UploadSlot>>,
    live: TimedMutex<Option<Live>>,
    refresh: Mutex<std::sync::Weak<PinFetch>>,
    released: Condvar,
    // Serialize foreground rechecks without locking out cached readdir.
    recheck: TimedMutex<()>,
    // A missing timestamp means the snapshot is for browsing only.
    listing: TimedMutex<Option<(Option<Instant>, Listing)>>,
    // Also changes when delta invalidates an already-empty listing while
    // a background pin is fetching it without the namespace lock.
    invalidations: AtomicU64,
    // A disk snapshot alone never authorizes speculative child requests.
    verified_generation: AtomicU64,
    // Parent listing that supplied a stale ID for this child.
    rejected_parent: Mutex<Option<Instant>>,
    requested: std::sync::atomic::AtomicBool,
}

// A transfer owns writer for namespace stability. While its immutable
// request is on the wire, local mutations serialize on the upload slot
// instead. Take the idle slot before writer, matching worker startup, so
// a local open cannot slip into a network-length wait during preparation.
struct EditGuard<'a> {
    _writer: Option<MutexGuard<'a, ()>>,
    transfer: Option<MutexGuard<'a, UploadSlot>>,
}

impl Node {
    fn edit(&self) -> EditGuard<'_> {
        let slot = self.upload.lock();
        if matches!(*slot, UploadSlot::Sending | UploadSlot::Edited(_)) {
            EditGuard {
                _writer: None,
                transfer: Some(slot),
            }
        } else {
            // A displaced inode belongs to a transfer still closing its slot.
            if matches!(*slot, UploadSlot::Replaced(_)) {
                drop(slot);
            }
            EditGuard {
                _writer: Some(self.writer.lock()),
                transfer: None,
            }
        }
    }
}

#[derive(Default)]
struct Index {
    paths: HashMap<String, Arc<Node>>,
    nodes: Vec<Arc<Node>>,
}

impl Index {
    fn node(&self, ino: INodeNo) -> Result<Arc<Node>> {
        self.nodes
            .get(ino.0.wrapping_sub(1) as usize)
            .cloned()
            .ok_or_else(|| error(libc::ESTALE))
    }

    // Match SQLite's subtree invalidation when a previously browsed
    // directory disappears or the same name acquires a different ID.
    fn forget(
        index: &Mutex<Self>,
        cache: &Cache,
        shared: Option<&shared::Shared>,
        detached: &[String],
    ) {
        if detached.is_empty() {
            return;
        }
        let nodes: Vec<_> = index
            .lock()
            .paths
            .values()
            .filter(|n| {
                detached
                    .iter()
                    .any(|d| std::path::Path::new(&n.path).starts_with(d))
            })
            .cloned()
            .collect();
        for node in nodes {
            node.invalidations.fetch_add(1, Ordering::Relaxed);
            *node.listing.lock() = None;
        }
        if let Some(shared) = shared {
            for path in detached {
                if let Ok(dir) = cache.relative(path) {
                    shared.forget(dir);
                }
            }
        }
    }

    fn register(&mut self, path: String) -> Arc<Node> {
        self.paths
            .entry(path.clone())
            .or_insert_with(|| {
                let node = Arc::new(Node {
                    ino: INodeNo(self.nodes.len() as u64 + 1),
                    path,
                    unlinked: false,
                    writer: Arc::new(TimedMutex::new("inode_writer", ())),
                    upload: Default::default(),
                    live: TimedMutex::new("inode_live", None),
                    refresh: Mutex::default(),
                    released: Condvar::new(),
                    recheck: TimedMutex::new("recheck", ()),
                    listing: TimedMutex::new("listing", None),
                    invalidations: AtomicU64::new(0),
                    verified_generation: AtomicU64::new(u64::MAX),
                    rejected_parent: Mutex::new(None),
                    requested: false.into(),
                });
                self.nodes.push(node.clone());
                node
            })
            .clone()
    }

    fn open_descendant(&self, path: &str) -> Option<Arc<Node>> {
        let prefix = format!("{path}/");
        self.paths
            .iter()
            .find(|(p, n)| p.starts_with(&prefix) && n.live.lock().is_some())
            .map(|(_, n)| n.clone())
    }

    // Called exclusively under the namespace write lock. Keep inode numbers
    // stable for the moved tree. An overwritten inode can still have readers,
    // but must never resolve to the new occupant of the same name.
    fn relocate(&mut self, from: &str, to: Option<&str>) {
        self.relocate_with_writer(from, to, None);
    }

    fn relocate_with_writer(&mut self, from: &str, to: Option<&str>, destination: Option<&Node>) {
        let prefix = format!("{from}/");
        let paths: Vec<_> = self
            .paths
            .keys()
            .filter(|p| p.as_str() == from || p.starts_with(&prefix))
            .cloned()
            .collect();
        for path in paths {
            let old = self.paths.remove(&path).unwrap();
            let inherited = destination.filter(|_| path == from);
            let node = Arc::new(Node {
                ino: old.ino,
                path: to.map_or_else(
                    || path.clone(),
                    |dest| format!("{dest}{}", &path[from.len()..]),
                ),
                unlinked: to.is_none(),
                writer: inherited
                    .map(|dst| dst.writer.clone())
                    .unwrap_or_else(|| Arc::new(TimedMutex::new("inode_writer", ()))),
                upload: inherited.map(|dst| dst.upload.clone()).unwrap_or_default(),
                live: TimedMutex::new("inode_live", old.live.lock().take()),
                refresh: Mutex::default(),
                released: Condvar::new(),
                recheck: TimedMutex::new("recheck", ()),
                listing: TimedMutex::new("listing", None),
                invalidations: AtomicU64::new(0),
                verified_generation: AtomicU64::new(u64::MAX),
                rejected_parent: Mutex::new(None),
                requested: false.into(),
            });
            self.nodes[old.ino.0 as usize - 1] = node.clone();
            if to.is_some() {
                self.paths.insert(node.path.clone(), node);
            }
        }
    }
}

pub struct Mount {
    thumbnails: Option<thumbnails::Provider>,
    local: Overlay,
    pub(crate) delta: Option<crate::delta::Worker>,
    refresh: Option<browse::Refresh>,
    pin_queue: Arc<actions::PinQueue>,
    next_directory: AtomicU64,
    directories: Mutex<HashMap<FileHandle, Arc<DirectoryPage>>>,
    pub(crate) notifier: Arc<std::sync::OnceLock<Notifier>>,
    // Stop accepting decisions before the write-back workers drain.
    conflicts: Option<conflicts::Server>,
    // Drop shared senders before the ordinary pool joins the history writer.
    pub(crate) shared_reads: Option<shared::reads::Pool>,
    pub(crate) reads: reads::Pool,
    uploads: Option<Arc<WriteBack>>,
    drive: Arc<dyn Drive>,
    pub(crate) cache: Arc<Cache>,
    pub(crate) shutdown: Option<std::sync::mpsc::Sender<crate::shutdown::Event>>,
    // Normal FUSE requests share this lock. A rename/unlink must change the
    // drive, journal paths and inode index without a concurrent open or flush.
    namespace: Arc<RwLock<()>>,
    index: Arc<Mutex<Index>>,
    trash_probe: Option<String>,
    tracker_ignore: bool,
    folder_indexing: Option<std::sync::mpsc::Sender<(String, bool)>>,
    shared: Option<Arc<shared::Shared>>,
    shared_refresh: Option<shared::browse::Refresh>,
    write: bool,
    ttl: Duration,
    started: SystemTime,
}

impl Mount {
    pub(crate) fn listing_reporter(&self) -> impl Fn() -> Option<String> + use<> {
        let queue = self.refresh.as_ref().map(|r| r.queue.clone());
        move || queue.as_ref().map(|q| q.report())
    }

    pub(crate) fn reconnect_reporter(&self) -> impl Fn() -> Option<&'static str> + use<> {
        let report = self.uploads.as_ref().map(|u| u.reporter());
        let drive = self.drive.clone();
        move || {
            if drive.disconnected() {
                Some("Network: reconnecting\n")
            } else if report.as_ref().is_some_and(|f| f()) {
                Some("Write-back: reconnecting\n")
            } else {
                None
            }
        }
    }

    fn reconnecting(&self) -> bool {
        self.drive.disconnected() || self.uploads.as_ref().is_some_and(|u| u.reconnecting())
    }

    pub(crate) fn auth_reporter(&self) -> impl Fn() -> Option<crate::auth_status::Issue> + use<> {
        let drive = self.drive.clone();
        move || drive.auth_issue()
    }

    pub(crate) fn review_listener(
        &self,
    ) -> Option<Arc<std::sync::OnceLock<std::os::unix::net::UnixListener>>> {
        self.conflicts.as_ref().map(|s| s.desktop.clone())
    }

    pub(crate) fn badges(&self) -> crate::badges::Source {
        let mut source =
            crate::badges::Source::new(&self.cache, self.drive.offline(), !self.ttl.is_zero());
        source.connectivity = self.drive.connectivity().cloned();
        source.shortcuts = self.shared.clone();
        source.folder_indexing = self.folder_indexing.is_some() && !self.ttl.is_zero();
        source.sharing = self.drive.sharing().is_some() && !self.drive.offline();
        source.recycle_tree = self.write && self.drive.can_recycle_tree();
        source.recycle_bin = self.drive.recycle_bin_url().map(str::to_owned);
        source
    }

    pub fn new(
        drive: Box<dyn Drive>,
        mut cache: Cache,
        write: bool,
        ttl: Duration,
    ) -> Result<Self> {
        cache.use_listing_ids = !ttl.is_zero();
        cache.bind(&*drive)?;
        cache.evict()?;
        event!(
            "mount prepared writable={write} metadata_ttl_s={}",
            ttl.as_secs()
        );
        let mut index = Index::default();
        index.register(cache.root().to_owned());
        let drive: Arc<dyn Drive> = drive.into();
        if let Some(link) = drive.connectivity() {
            link.start_probes(Arc::downgrade(&drive))?;
            // Unit fixtures supply their own link events.
            if !cfg!(test) {
                link.watch_manager();
            }
        }
        let pin_queue =
            actions::PinQueue::new(DEFAULT_CACHE_REFRESH_MIB, cache.recent_reads.clone());
        Ok(Self {
            thumbnails: None,
            local: Overlay::load(&cache, Rules::new(Vec::new(), None)?)?,
            delta: None,
            refresh: None,
            pin_queue: Arc::new(pin_queue),
            next_directory: AtomicU64::new(1),
            directories: Mutex::default(),
            notifier: Arc::default(),
            conflicts: None,
            reads: reads::Pool::default(),
            uploads: None,
            shutdown: None,
            drive,
            cache: Arc::new(cache),
            namespace: Arc::new(RwLock::new(())),
            index: Arc::new(Mutex::new(index)),
            trash_probe: None,
            tracker_ignore: false,
            folder_indexing: None,
            shared: None,
            shared_refresh: None,
            shared_reads: None,
            write,
            ttl,
            started: SystemTime::now(),
        })
    }

    pub fn with_rules(mut self, rules: Rules) -> Self {
        self.local.rules = rules;
        self
    }

    pub fn with_tracker_ignore(mut self, enabled: bool) -> Self {
        self.tracker_ignore = enabled;
        self
    }

    /// Replay saved mount-relative paths to the desktop worker before accepting edits.
    pub fn with_folder_indexing(
        mut self,
        updates: std::sync::mpsc::Sender<(String, bool)>,
    ) -> Result<Self> {
        {
            let db = self.cache.lookup.lock();
            let mut query = db.prepare("SELECT path FROM search_exclusions WHERE root=?")?;
            for row in query.query_map([self.cache.root()], |r| r.get::<_, String>(0))? {
                let path = row?;
                let relative = self.cache.relative(&path)?;
                if relative != "/" {
                    updates.send((relative.to_owned(), true))?;
                }
            }
        }
        self.tracker_ignore = true;
        self.folder_indexing = Some(updates);
        Ok(self)
    }

    pub fn with_cloud_thumbnails(
        mut self,
        mount: &std::path::Path,
        enabled: bool,
        limit: std::num::NonZeroU16,
    ) -> Self {
        if enabled {
            self.thumbnails = thumbnails::Provider::start(
                mount,
                self.drive.clone(),
                self.cache.clone(),
                usize::from(limit.get()),
            )
            .inspect_err(|e| {
                eprintln!("Warning: continuing without OneDrive thumbnails: {e:#}. Desktop previews may download originals.");
            })
            .ok();
        }
        self
    }

    pub fn with_no_trash(mut self, enabled: bool) -> Self {
        self.trash_probe = (enabled && self.write).then(|| {
            let root = self.cache.root().trim_end_matches('/');
            let uid = rustix::process::geteuid().as_raw();
            format!("{root}/.Trash-{uid}")
        });
        self
    }

    pub fn with_cache_refresh_mib(self, mib: u32) -> Self {
        self.pin_queue.set_limit(mib);
        self
    }

    pub fn with_delta(self, interval: Duration) -> Result<Self> {
        self.with_delta_options(interval, false)
    }

    pub fn with_delta_options(mut self, interval: Duration, polling_only: bool) -> Result<Self> {
        if interval.is_zero() || self.ttl.is_zero() || self.drive.offline() {
            return Ok(self);
        }
        let (namespace, index) = (self.namespace.clone(), self.index.clone());
        let (cache, notifier) = (self.cache.clone(), self.notifier.clone());
        let refresh = browse::Refresh::start(&self)?;
        let queue = refresh.queue.clone();
        self.refresh = Some(refresh);
        let mut pins = actions::Refresh::start(&self)?;
        self.delta = Some(crate::delta::Worker::start(
            self.drive.clone(),
            cache.clone(),
            interval,
            polling_only,
            move |root, batch| {
                // An unchanged poll only advances the cursor. Waiting for a
                // write lock behind a paged listing would stall other readers.
                let guard = batch.may_invalidate().then(|| namespace.write());
                let dirty = cache.apply_delta(root, batch)?;
                if dirty.is_empty() {
                    pins.schedule(&dirty);
                    if guard.is_some() {
                        queue.reset_flight();
                    }
                    return Ok(());
                }
                let nodes = index.lock().paths.values().cloned().collect::<Vec<_>>();
                let mut parents = HashMap::new();
                for n in &nodes {
                    if dirty.contains(&n.path) {
                        n.invalidations.fetch_add(1, Ordering::Relaxed);
                        let listed = n.listing.lock().take().is_some();
                        if ((listed && n.requested.load(Ordering::Relaxed))
                            || queue.refresh_requested(n))
                            && cache.needs_refresh(&n.path).unwrap_or(false)
                        {
                            queue.schedule(n);
                        }
                        parents.insert(n.path.as_str(), n.ino);
                    }
                }
                // A cold listing has no membership index yet. Restart it
                // after applying all generation changes from this batch.
                queue.reset_flight();
                drop(guard);
                pins.schedule(&dirty);
                if let Some(notify) = notifier.get() {
                    for n in &nodes {
                        let (dir, name) = split(&n.path);
                        if !name.is_empty()
                            && let Some(parent) = parents.get(dir)
                        {
                            refresh_entry(notify, *parent, name, n.ino);
                        }
                    }
                    for ino in parents.values() {
                        let _ = notify.inval_inode(*ino, -1, 0);
                    }
                }
                Ok(())
            },
        )?);
        Ok(self)
    }

    fn schedule_saved_files(&self, uploads: &WriteBack) -> Result<()> {
        for entry in self.cache.pending()? {
            if entry.state == "queued" {
                uploads.save(&entry.path, None, false);
            } else if entry.queued() || self.cache.can_resume(&*self.drive, &entry) {
                uploads.schedule(&entry.path);
            }
        }
        Ok(())
    }

    pub fn with_write_back(mut self) -> Result<Self> {
        self.writable()?;
        if self.drive.offline() {
            self.uploads = Some(Arc::default());
            return Ok(self);
        }
        let (drive, cache) = (self.drive.clone(), self.cache.clone());
        let (namespace, index) = (self.namespace.clone(), self.index.clone());
        let notifier = self.notifier.clone();
        let browse = self.refresh.as_ref().map(|r| r.queue.clone());
        let member_changed = move |parent: &Arc<Node>| match &browse {
            Some(queue) => queue.member_changed(parent),
            None => parent.invalidations.fetch_add(1, Ordering::Relaxed),
        };
        let check = drive.clone();
        let probe = move || match check.connectivity() {
            Some(link) => link.probe(None, || check.probe_connection()),
            None => check.probe_connection(),
        };
        #[cfg(test)]
        let loopback = crate::graph::LOOPBACK.get();
        self.uploads = Some(Arc::new(WriteBack::start(probe, move |job| {
            #[cfg(test)]
            crate::graph::LOOPBACK.set(loopback);
            let path = job.path.as_str();
            let names = namespace.read();
            if job.yield_if_paused() {
                return Ok(());
            }
            let (dir, name) = split(path);
            if office_lock(path) && job.superseded() {
                return Ok(());
            }
            if cache.deleting(path)? {
                let relative = cache.relative(path)?;
                let Some(delete) = cache.claim_delete(path)? else {
                    return Ok(());
                };
                job.clear_lock();
                drop(names);
                let result = delete.send(&*drive, relative);
                let guard = namespace.write();
                if let Err(e) = &result
                    && let Some(delay) = e.downcast_ref::<crate::drive::NamespaceDeferred>()
                {
                    cache.defer_delete(path)?;
                    job.reconnect(delay.0);
                    return Ok(());
                }
                let restored = cache.finish_delete(path, &delete, &result)?;
                if result.is_ok() {
                    let parent = index.lock().register(dir.into());
                    parent.invalidations.fetch_add(1, Ordering::Relaxed);
                    if !delete.folder && office_lock(path) {
                        // Match finish_delete's disk invalidation even when
                        // CREATE arrives too late to wait for this worker.
                        *parent.listing.lock() = None;
                    } else if let Some((_, listing)) = parent.listing.lock().as_mut() {
                        crate::moves::remove_source(listing, name, &delete.version);
                    }
                    if cache.delete_ready(dir)? {
                        job.wake_parent(dir);
                    }
                    job.namespace_published();
                    return Ok(());
                }
                // A failed child also cancels every queued ancestor. Force
                // the next lookup to see the current remote contents.
                let mut changed = Vec::new();
                for path in &restored {
                    let (dir, name) = split(path);
                    let parent = index.lock().register(dir.into());
                    parent.invalidations.fetch_add(1, Ordering::Relaxed);
                    *parent.listing.lock() = None;
                    changed.push((parent.ino, name));
                }
                // A waiting CREATE can hold the kernel directory lock needed
                // by inval_entry. Let it recheck the restored name first.
                job.delete_restored();
                drop(guard);
                if let Some(notify) = notifier.get() {
                    for (ino, name) in changed {
                        let _ = notify.inval_entry(ino, OsStr::new(name));
                        let _ = notify.inval_inode(ino, -1, 0);
                    }
                }
                return Ok(());
            }
            if cache.pending_folder(dir)? {
                // A parent failed or conflicted. Keep its children queued
                // for a later sync instead of racing it or creating orphans.
                return Ok(());
            }
            if cache.pending_folder(path)? {
                let Some(claim) = cache.claim_folder(path)? else {
                    return Ok(());
                };
                drop(names);
                let result =
                    cache.reconcile_folder(&*drive, path, Some(claim), |item, children| {
                        // Publish under the two listing locks, in parent-first
                        // order. Unrelated FUSE operations can keep running.
                        let _names = namespace.read();
                        let (node, parent) = {
                            let mut index = index.lock();
                            (index.register(path.into()), index.register(dir.into()))
                        };
                        let mut cached = parent.listing.lock();
                        let mut contents = node.listing.lock();
                        cache.publish_folder(path, &item, &children)?;
                        member_changed(&parent);
                        if let Some((_, listing)) = cached.as_mut() {
                            listing.insert(name.into(), item);
                        }
                        *contents = Some((Some(Instant::now()), children));
                        Ok(())
                    });
                if let Err(e) = &result
                    && let Some(delay) = e.downcast_ref::<crate::drive::NamespaceDeferred>()
                {
                    job.reconnect(delay.0);
                    return Ok(());
                }
                return result.inspect(|_| job.namespace_published());
            }
            if cache.move_source(path)?.is_some() {
                // Both names remain reserved by the journal. No FUSE or
                // listing lock is held across the conditional remote move.
                drop(names);
                let (source, old, moved, confirmed) =
                    match cache.transfer_move(&*drive, path, false) {
                        Err(e) => {
                            let Some(delay) = e.downcast_ref::<crate::drive::NamespaceDeferred>()
                            else {
                                return Err(e);
                            };
                            job.reconnect(delay.0);
                            return Ok(());
                        }
                        Ok(moved) => moved,
                    };
                let (src_dir, src_name) = split(&source);
                let (src, dst, node) = {
                    let mut index = index.lock();
                    (
                        index.register(src_dir.into()),
                        index.register(dir.into()),
                        index.register(path.into()),
                    )
                };
                // A range read may still be verifying the old path over
                // the network. Don't block the whole mount while it finishes.
                let (guard, mut live) = loop {
                    let guard = namespace.write();
                    if let Some(live) = node.live.try_lock() {
                        break (guard, live);
                    }
                    drop(guard);
                    drop(node.live.lock());
                };
                cache
                    .commit_move(path, &moved, confirmed)
                    .inspect_err(|err| cache.move_failed(path, err))?;
                member_changed(&src);
                if !Arc::ptr_eq(&src, &dst) {
                    member_changed(&dst);
                }
                if let Some((_, listing)) = src.listing.lock().as_mut() {
                    crate::moves::remove_source(listing, src_name, &old);
                }
                if let Some((_, listing)) = dst.listing.lock().as_mut() {
                    listing.insert(name.into(), moved.clone());
                }
                if let Some(Live {
                    contents: Contents::Ranged(item, _),
                    ..
                }) = live.as_mut()
                {
                    *item = moved;
                }
                drop(live);
                drop(guard);
                job.namespace_published();
                return cache.evict();
            }
            let (node, parent) = {
                let mut index = index.lock();
                (index.register(path.into()), index.register(dir.into()))
            };
            let slot = node.upload.lock();
            let writer = node.writer.lock();
            let mut live = node.live.lock();
            // A temporary name can be reused while the previous worker
            // is waiting for the namespace or inode.
            if job.newer_save_waiting() {
                return Ok(());
            }
            // The timer may refer to a renamed temp file or a superseded
            // edit. The next successful close/fsync schedules a fresh timer.
            if let Some(l) = live.as_mut()
                && l.writer
                && (l.dirty || l.failed)
            {
                l.upload_deferred = l.failed || !job.defer_writing_temp();
                return Ok(());
            }
            let timestamp = cache.queued_time(path)?;
            let replaceable = if timestamp.is_none() {
                let Some(entry) = cache.background_upload(&*drive, path)? else {
                    return Ok(());
                };
                entry.state == "queued"
            } else {
                false
            };
            if job.yield_if_paused() {
                return Ok(());
            }
            // Keep this inode stable during the upload. Do not block unrelated
            // names or hold the SQLite or directory lock over the network.
            let mut slot = replaceable.then_some(slot);
            drop(names);
            let mut replaced = false;
            let mut publish = || -> Result<()> {
                let mut followup = None;
                let item = if let Some(update) = &timestamp {
                    // The writer still protects the name and version. A
                    // timestamp request does not change the file contents,
                    // so lookups can use the local time overlay meanwhile.
                    let item = if let Some(reply) = cache.begin_time_request(path, update) {
                        reply
                    } else {
                        MutexGuard::unlocked(&mut live, || cache.send_time(&*drive, path, update))
                            .inspect_err(|err| {
                            let latest = cache.end_time_request(path);
                            if cache.time_failed(path, &latest, err).is_err() {
                                event!("failed to record timestamp request failure");
                            }
                        })?
                    };
                    let latest = cache.timestamp(path)?.context("Missing active timestamp")?;
                    if latest.modified != update.modified {
                        followup = Some(latest.modified);
                    }
                    item
                } else {
                    // Only the network call can overlap new local saves.
                    // Close the slot before processing errors or publishing.
                    MutexGuard::unlocked(&mut live, || {
                        crate::writeback::with_queue_retry(|| {
                            cache.transfer_with(&*drive, path, |send| {
                                let Some(mut active) = slot.take() else {
                                    return send();
                                };
                                *active = UploadSlot::Sending;
                                let result = MutexGuard::unlocked(&mut active, send);
                                let slot = std::mem::take(&mut *active);
                                drop(active);
                                if let UploadSlot::Replaced(blob) | UploadSlot::Edited(blob) = slot
                                {
                                    replaced = true;
                                    cache.cleanup_superseded(blob);
                                }
                                result
                            })
                        })
                    })?
                };
                // Serialize publication with list refreshes and sibling
                // uploads. Apply only this member to the persistent snapshot.
                let mut cached = parent.listing.lock();
                if let Some(update) = &timestamp {
                    cache
                        .commit_modified(path, &update.version, &item, followup)
                        .inspect_err(|_| {
                            cache.retain_time_reply(path, &item);
                            job.ensure_followup();
                        })?;
                    cache.end_time_request(path);
                    replaced = followup.is_some();
                    if replaced {
                        job.ensure_followup();
                    }
                    if let Some(Live {
                        contents: Contents::Ranged(current, _),
                        ..
                    }) = live.as_mut()
                        && current.version.as_ref() == Some(&update.version)
                    {
                        *current = item.clone();
                    }
                } else {
                    cache.publish_transfer(path, &item, live.is_some(), replaced)?;
                }
                // A cold prefetch has no snapshot to patch or compare.
                let old = member_changed(&parent);
                if let Some((_, listing)) = cached.as_mut() {
                    // The confirmed file patch leaves folder identities and
                    // the original verification time unchanged.
                    if !item.folder
                        && listing.get(name).is_none_or(|entry| !entry.folder)
                        && parent.verified_generation.load(Ordering::Acquire) == old
                    {
                        parent
                            .verified_generation
                            .store(old.wrapping_add(1), Ordering::Release);
                    }
                    listing.insert(name.into(), item);
                }
                Ok(())
            };
            if let Err(err) = publish() {
                if timestamp.is_some() {
                    return Err(err);
                }
                if let Some(deferred) = err.downcast_ref::<crate::drive::UploadDeferred>() {
                    job.reconnect(deferred.0);
                    if cache.background_upload(&*drive, path)?.is_none() {
                        return Err(err);
                    }
                    return Ok(());
                }
                if let Some(lock) = err.downcast_ref::<crate::drive::UploadLocked>() {
                    job.retry_locked(lock.0);
                    return Ok(());
                }
                if let Some(live) = live.as_mut()
                    && live.working.is_none()
                {
                    live.upload_failed = !live.failed;
                    live.failed = true;
                }
                job.clear_lock();
                return Err(err);
            }
            job.uploaded(replaced);
            drop(live);
            drop(writer);
            cache.evict()
        })?));
        if let Some(link) = self.drive.connectivity() {
            self.uploads.as_ref().unwrap().monitor(link);
        }
        self.conflicts = Some(conflicts::Server::start(&self)?);
        event!("write-back enabled");
        Ok(self)
    }

    // Signal once per FUSE callback, before taking filesystem locks. Internal
    // work (including registering each entry in readdir) is not new activity.
    fn request_activity(
        &self,
        operation: &'static str,
    ) -> Option<crate::logging::foreground::Request> {
        if let Some(worker) = &self.delta {
            worker.activity();
        }
        request(operation)
    }

    fn lock_index(&self) -> MutexGuard<'_, Index> {
        measure("index", || self.index.lock())
    }

    fn node(&self, ino: INodeNo) -> Result<Arc<Node>> {
        let node = self.lock_index().node(ino)?;
        crate::logging::foreground::names(&node.path, None);
        Ok(node)
    }

    fn child(&self, parent: INodeNo, name: &OsStr) -> Result<Arc<Node>> {
        let name = name
            .to_str()
            .filter(|s| valid_name(s))
            .ok_or_else(|| error(libc::EINVAL))?;
        crate::logging::foreground::names(name, None);
        let dir = self.node(parent)?;
        if dir.unlinked {
            bail!(error(libc::ESTALE));
        }
        let path = format!("{}/{name}", dir.path.trim_end_matches('/'));
        Ok(self.lock_index().register(path))
    }

    fn parent(&self, n: &Node) -> Arc<Node> {
        let parent = if n.path == self.cache.root() {
            self.cache.root()
        } else {
            split(&n.path).0
        };
        self.lock_index().register(parent.to_owned())
    }

    fn writable(&self) -> Result<()> {
        if !self.write {
            bail!(error(libc::EROFS));
        }
        Ok(())
    }

    fn ordinary_write(&self, n: &Node, tree: bool) -> Result<()> {
        self.writable()?;
        if self.tracker_name(n)? && self.visible_attr(n, false)?.is_none() {
            bail!(error(libc::EPERM));
        }
        if self.cache.deleting(&n.path)? {
            bail!(error(libc::EBUSY));
        }
        if let Some(shared) = &self.shared {
            shared.guard_mutation(self.cache.relative(&n.path)?, tree)?;
        }
        Ok(())
    }

    // A parent refresh can commit a replacement between a successful
    // handoff and publication. Only retry an ordinary, still-listed member.
    fn replacement_folder_id(&self, path: &str) -> Result<String> {
        let (parent, name) = split(path);
        let snapshot = self
            .cache
            .browse_snapshot(parent)?
            .ok_or_else(|| error(libc::ESTALE))?;
        let relative = self.cache.relative(path)?;
        if snapshot.age.is_none()
            || snapshot
                .links
                .as_ref()
                .is_some_and(|links| links.contains_key(name))
            || self.shared.as_ref().is_some_and(|s| s.protected(relative))
        {
            bail!(error(libc::ESTALE));
        }
        snapshot
            .items
            .get(name)
            .filter(|item| item.folder)
            .and_then(|item| item.version.as_ref())
            .map(|v| v.id.clone())
            .ok_or_else(|| error(libc::ESTALE))
    }

    fn cached_listing<'a>(
        &self,
        dir: &Node,
        cached: &'a mut Option<(Option<Instant>, Listing)>,
    ) -> Result<&'a Listing> {
        ensure!(!self.ttl.is_zero(), error(libc::ENETDOWN));
        if cached.is_none()
            && let Some(snapshot) = self.cache.browse_snapshot(&dir.path)?
        {
            *cached = Some((None, snapshot.items));
        }
        cached
            .as_ref()
            .map(|(_, items)| items)
            .ok_or_else(|| error(libc::ENETDOWN))
    }

    fn with_listing<T>(
        &self,
        dir: &Arc<Node>,
        browse: bool,
        f: impl FnOnce(&Listing) -> T,
    ) -> Result<T> {
        if dir.unlinked {
            bail!(error(libc::ESTALE));
        }
        let recheck = (!browse && self.refresh.is_some()).then(|| dir.recheck.lock());
        dir.requested.store(true, Ordering::Relaxed);
        let mut cached = dir.listing.lock();
        if let Some(path) = self.local.path(&dir.path)? {
            return Ok(f(&Local(path).list("/")?));
        }
        if self.cache.pending_folder(&dir.path)? {
            // There is no confirmed remote listing yet. readdir overlays
            // the file and folder journals, and lookup checks them first.
            return Ok(f(&Listing::new()));
        }
        // Reconnecting must not make cached lookups wait on a remote TTL
        // refresh. Never treat a missing snapshot as an empty directory.
        if browse && self.shared.is_none() && self.reconnecting() {
            return Ok(f(self.cached_listing(dir, &mut cached)?));
        }
        let tracked = self.delta.as_ref().is_some_and(|w| w.healthy());
        let ttl = if let Some(shared) = &self.shared
            && (!tracked || shared.needs_short_ttl(self.cache.relative(&dir.path)?))
        {
            self.ttl.min(Duration::from_secs(30))
        } else if tracked {
            self.ttl.max(Duration::from_secs(3600))
        } else {
            self.ttl
        };
        if let Some(refresh) = self.refresh.as_ref().filter(|_| browse) {
            if cached.is_none()
                && let Some(snapshot) = self.cache.browse_snapshot(&dir.path)?
            {
                let mut age = snapshot.age;
                if self.thumbnails.is_some()
                    && snapshot.items.values().any(|i| !i.folder)
                    && !snapshot.items.values().any(|i| i.has_thumbnail.is_some())
                {
                    // Delta can otherwise renew an old listing without previews.
                    age = None;
                }
                if let Some(shared) = &self.shared {
                    if snapshot
                        .links
                        .as_ref()
                        .is_none_or(|links| !links.is_empty())
                    {
                        age = None;
                    }
                    let links = snapshot.links.unwrap_or_default();
                    shared.publish(&self.cache, &dir.path, &snapshot.items, &links)?;
                }
                event!("directory disk hit entries={}", snapshot.items.len());
                if age.is_some_and(|a| a < ttl) {
                    self.pin_queue.check_listing(&dir.path, &snapshot.items);
                }
                let stamp = age.and_then(|age| Instant::now().checked_sub(age));
                *cached = Some((stamp, snapshot.items));
            }
            if let Some((stamp, items)) = cached.as_ref() {
                if stamp.is_none_or(|when| when.elapsed() >= ttl) {
                    refresh.queue.browsed(dir);
                }
                return Ok(f(items));
            }
        }
        if cached
            .as_ref()
            .and_then(|p| p.0)
            .is_none_or(|when| when.elapsed() >= ttl)
        {
            if self.shared.is_none()
                && cached.is_none()
                && !self.ttl.is_zero()
                && let Some((age, items)) = self.cache.directory(&dir.path, ttl)?
            {
                event!("directory disk hit entries={}", items.len());
                if self.refresh.is_some() {
                    self.pin_queue.check_listing(&dir.path, &items);
                }
                *cached = Some((
                    Some(Instant::now().checked_sub(age).unwrap_or_else(Instant::now)),
                    items,
                ));
            } else {
                let relative = self.cache.relative(&dir.path)?;
                let generation = dir.invalidations.load(Ordering::Relaxed);
                let _probe = self.refresh.as_ref().filter(|_| !browse).map(|r| {
                    let guard = r.queue.foreground();
                    r.queue.supersede(dir);
                    guard
                });
                let fetch = || -> Result<_> {
                    if browse
                        && let Some(refresh) = &self.refresh
                        // A previously saved root may have been invalidated
                        // by a synchronous mutation while verification ran.
                        && self.cache.snapshot(&dir.path)?.is_none()
                        && let Some(result) = measure("listing_join", || refresh.queue.join(dir))
                    {
                        let (items, links, id) = result?;
                        return Ok((items, self.shared.is_some().then_some(links), id));
                    }
                    let _foreground = self
                        .refresh
                        .as_ref()
                        .filter(|_| browse)
                        .map(|r| r.queue.foreground());
                    if self.shared.is_some() {
                        let (items, links) =
                            measure("listing_fetch", || self.drive.list_with_shortcuts(relative))?;
                        Ok((items, Some(links), None))
                    } else {
                        Ok((
                            measure("listing_fetch", || self.drive.list(relative))?,
                            None,
                            None,
                        ))
                    }
                };
                let (mut items, mut links, folder_id) = if recheck.is_some() {
                    let previous = self.cache.snapshot(&dir.path)?;
                    let start = Instant::now();
                    let result = MutexGuard::unlocked(&mut cached, fetch);
                    if let Some((Some(when), items)) = &*cached
                        && *when >= start
                    {
                        return Ok(f(items));
                    }
                    if generation != dir.invalidations.load(Ordering::Relaxed)
                        || previous != self.cache.snapshot(&dir.path)?
                    {
                        bail!(error(libc::ESTALE));
                    }
                    result?
                } else {
                    match fetch() {
                        // This lookup may itself have detected the outage.
                        Err(err) if browse && self.can_retry_cached(&err) => {
                            return Ok(f(self.cached_listing(dir, &mut cached)?));
                        }
                        result => result?,
                    }
                };
                if !self.ttl.is_zero() {
                    let stored = self.cache.store_verified_listing(
                        &dir.path,
                        &items,
                        links.as_ref(),
                        folder_id.as_deref(),
                    );
                    let detached = match stored {
                        Err(err)
                            if browse
                                && folder_id.is_some()
                                && generation == dir.invalidations.load(Ordering::Relaxed)
                                && err
                                    .downcast_ref::<io::Error>()
                                    .and_then(io::Error::raw_os_error)
                                    == Some(libc::ESTALE) =>
                        {
                            let id = self.replacement_folder_id(&dir.path)?;
                            let _foreground = self.refresh.as_ref().map(|r| r.queue.foreground());
                            // A path can change away and back during enumeration.
                            // Bind the entries to the ID, then check the path too.
                            let (listed, shortcuts) = self
                                .drive
                                .list_folder_id(relative, &id)
                                .and_then(|page| {
                                    self.drive.verify_folder_id(relative, &id)?;
                                    Ok(page)
                                })
                                .map_err(|e| {
                                    if e.is::<crate::drive::FolderChanged>() {
                                        err
                                    } else {
                                        e
                                    }
                                })?;
                            items = listed;
                            links = self.shared.is_some().then_some(shortcuts);
                            ensure!(
                                generation == dir.invalidations.load(Ordering::Relaxed),
                                error(libc::ESTALE)
                            );
                            self.cache.store_verified_listing(
                                &dir.path,
                                &items,
                                links.as_ref(),
                                Some(&id),
                            )?
                        }
                        other => other?,
                    };
                    Index::forget(&self.index, &self.cache, self.shared.as_deref(), &detached);
                    if self.refresh.is_some() {
                        self.pin_queue.check_listing(&dir.path, &items);
                    }
                } else if self.write {
                    let detached = self.cache.observe_folders(&dir.path, &items);
                    Index::forget(&self.index, &self.cache, self.shared.as_deref(), &detached);
                }
                if let (Some(shared), Some(links)) = (&self.shared, &links) {
                    shared.publish(&self.cache, &dir.path, &items, links)?;
                }
                event!("directory refreshed entries={}", items.len());
                *cached = Some((Some(Instant::now()), items));
                dir.verified_generation.store(generation, Ordering::Release);
            }
        }
        Ok(f(&cached.as_ref().unwrap().1))
    }

    fn can_retry_cached(&self, err: &anyhow::Error) -> bool {
        self.shared.is_none() && self.drive.disconnected() && crate::drive::interrupted(err)
    }

    fn lookup_item(&self, n: &Node) -> Result<Option<Item>> {
        self.item(n, false)
    }

    fn item(&self, n: &Node, browse: bool) -> Result<Option<Item>> {
        if n.unlinked {
            bail!(error(libc::ESTALE));
        }
        if n.path == self.cache.root() {
            return Ok(Some(Item {
                content: None,
                has_thumbnail: None,
                shared: false,
                version: None,
                folder: true,
                size: 0,
                modified: self.started,
            }));
        }
        if let Some(path) = self.local.path(&n.path)? {
            return path.try_exists()?.then(|| Local::item(&path)).transpose();
        }
        if self.cache.deleting(&n.path)? {
            return Ok(None);
        }
        match self.cache.move_view(&n.path)? {
            Some(crate::moves::View::Hidden) => return Ok(None),
            Some(crate::moves::View::Destination(item)) => return Ok(Some(item)),
            None => {}
        }
        let (_, name) = split(&n.path);
        if let Some(item) = self.cache.unsynced(&n.path)? {
            return Ok(Some(item));
        }
        self.with_listing(&self.parent(n), browse, |items| items.get(name).cloned())
    }

    fn visible_attr(&self, n: &Node, browse: bool) -> Result<Option<FileAttr>> {
        let live = n.live.lock();
        let mut item = match live.as_ref().map(|l| &l.contents) {
            Some(Contents::Ranged(item, _)) => Some(item.clone()),
            Some(Contents::Complete(file)) => Some(Item::local(file)?),
            None => self.item(n, browse)?,
        };
        if let Some(item) = &mut item
            && !item.folder
            && !n.unlinked
            && let Some(update) = self.cache.timestamp(&n.path)?
            && (item.version.as_ref() == Some(&update.version)
                || (item.version.is_none()
                    && live.is_some()
                    && self.cache.cached_version(&n.path).ok().as_ref() == Some(&update.version)))
        {
            item.modified = update.modified;
        }
        drop(live);
        // Files also enumerates subdirectories just to count their entries.
        // Wait for a file lookup, but publish before GIO checks its cache.
        if browse
            && let (Some(provider), Some(item)) = (&self.thumbnails, &item)
            && thumbnails::eligible(&n.path, item)
            && self.local.path(&n.path)?.is_none()
            && let Ok(relative) = self.cache.relative(&n.path)
        {
            provider.offer_at(&n.path, relative, item, None, true);
        }
        Ok(item.map(|item| self.item_attr(n.ino, item)))
    }

    fn attr(&self, n: &Node) -> Result<FileAttr> {
        self.visible_attr(n, false)?
            .ok_or_else(|| error(libc::ENOENT))
    }

    fn tracker_name(&self, n: &Node) -> Result<bool> {
        let (parent, name) = split(&n.path);
        if name != TRACKER_NAME {
            return Ok(false);
        }
        if self.folder_indexing.is_some() {
            return Ok(self
                .cache
                .lookup
                .lock()
                .prepare_cached("SELECT 1 FROM search_exclusions WHERE root=? AND path=?")?
                .exists([self.cache.root(), parent])?);
        }
        Ok(self.tracker_ignore && parent == self.cache.root())
    }

    // GIO probes .Trash-$uid with lstat; a non-directory disables Trash.
    // LocalSearch checks .trackerignore by name before descending. Keep both
    // markers out of directory copies, cache snapshots and pin traversal.
    // An ordinary lookup must establish absence before returning either one.
    fn marker_attr(&self, ino: INodeNo) -> FileAttr {
        let mut attr = self.item_attr(
            ino,
            Item {
                content: None,
                has_thumbnail: None,
                shared: false,
                size: 0,
                modified: self.started,
                folder: false,
                version: None,
            },
        );
        attr.perm = if ino == TRACKER_MARKER { 0o444 } else { 0 };
        attr
    }

    fn trash_probe(&self, n: &Node) -> bool {
        self.trash_probe.as_deref() == Some(n.path.as_str())
    }

    fn item_attr(&self, ino: INodeNo, item: Item) -> FileAttr {
        let t = item.modified;
        FileAttr {
            ino,
            size: item.size,
            blocks: item.size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: if item.folder {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: (if item.folder { 0o500 } else { 0o400 }) | if self.write { 0o200 } else { 0 },
            nlink: if item.folder { 2 } else { 1 },
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    // Reads can use the journal overlay immediately. A write needs the
    // version returned by the rename. Release the namespace for publication,
    // then resolve the inode or name again in case it moved while we waited.
    fn access_node(
        &self,
        write: bool,
        resolve: impl Fn() -> Result<Arc<Node>>,
    ) -> Result<(parking_lot::RwLockReadGuard<'_, ()>, Arc<Node>)> {
        loop {
            let guard = measure("namespace_read", || self.namespace.read());
            let node = resolve()?;
            if write
                && let Some(uploads) = &self.uploads
                && let Some(path) = self.cache.rename_destination(&node.path)?
            {
                drop(guard);
                self.wait_for_rename(uploads, &path)?;
                continue;
            }
            return Ok((guard, node));
        }
    }

    fn wait_for_rename(&self, uploads: &WriteBack, path: &str) -> Result<()> {
        measure("queued_rename", || uploads.wait_for_folder(path));
        ensure!(self.cache.move_source(path)?.is_none(), error(libc::EBUSY));
        Ok(())
    }

    fn open_existing(&self, ino: INodeNo, flags: OpenFlags, pid: u32) -> Result<FileHandle> {
        if let Some(shared) = &self.shared
            && shared::virtual_ino(ino)
        {
            return shared.open(self, ino, flags, pid);
        }
        let write = flags.0 & (libc::O_ACCMODE | libc::O_TRUNC) != libc::O_RDONLY;
        if ino == TRACKER_MARKER && self.tracker_ignore {
            if write {
                bail!(error(libc::EROFS));
            }
            return Ok(FileHandle(0));
        }
        let deadline = Instant::now() + Duration::from_millis(50);
        loop {
            let (names, node) = self.access_node(write, || self.node(ino))?;
            if write {
                // close() waits for FLUSH, but RELEASE can still be queued
                // when the same app immediately reopens for writing. Wait
                // only for a clean writer, before doing any I/O. A rename
                // can replace the node while we wait, so resolve it again.
                let mut live = node.live.lock();
                if live
                    .as_ref()
                    .is_some_and(|l| l.writer && !l.dirty && !l.failed)
                    && Instant::now() < deadline
                {
                    drop(names);
                    measure("handle_release", || {
                        node.released.wait_until(&mut live, deadline)
                    });
                    continue;
                }
            }
            return self.begin_for(&node, flags, false, Some((ino, pid)));
        }
    }

    fn create_file(
        &self,
        parent: INodeNo,
        name: &OsStr,
        flags: OpenFlags,
    ) -> Result<(FileAttr, FileHandle)> {
        let mut retry = self.uploads.as_ref();
        loop {
            let (namespace, n) = self.access_node(true, || self.child(parent, name))?;
            if self.trash_probe(&n) || self.tracker_name(&n)? {
                bail!(error(libc::EEXIST));
            }
            match self.begin(&n, flags, true) {
                Ok(fh) => return Ok((self.attr(&n)?, fh)),
                Err(e) => {
                    let Some(uploads) = retry.take() else {
                        return Err(e);
                    };
                    // The worker can claim the delete even during recreate_lock.
                    // It needs the namespace exclusively to publish the result.
                    if !office_lock(&n.path)
                        || e.downcast_ref::<io::Error>()
                            .and_then(io::Error::raw_os_error)
                            != Some(libc::EBUSY)
                        || !self.cache.deleting(&n.path)?
                        || self.cache.delete_ready(&n.path)?
                    {
                        return Err(e);
                    }
                    drop(namespace);
                    measure("queued_delete", || uploads.wait_for_publication(&n.path));
                    // A successful delete evicts the cached name. Another
                    // editor may already have claimed it on OneDrive.
                    if self.cache.deleting(&n.path)? {
                        return Err(e);
                    }
                    let occupied = self.drive.lock_exists(self.cache.relative(&n.path)?);
                    if !matches!(occupied, Ok(false)) {
                        // A second CREATE must not reuse the deletion's cached
                        // absence, even if verification failed.
                        let _guard = measure("namespace_write", || self.namespace.write());
                        let dir = self.parent(&n);
                        dir.invalidations.fetch_add(1, Ordering::Relaxed);
                        *dir.listing.lock() = None;
                        self.cache.invalidate(&n.path)?;
                        occupied?;
                        bail!(error(libc::EEXIST));
                    }
                    // Resolve the name again: a failed delete can restore a lock.
                }
            }
        }
    }

    fn begin(&self, n: &Node, flags: OpenFlags, create: bool) -> Result<FileHandle> {
        self.begin_for(n, flags, create, None)
    }

    fn begin_for(
        &self,
        n: &Node,
        flags: OpenFlags,
        create: bool,
        caller: Option<(INodeNo, u32)>,
    ) -> Result<FileHandle> {
        if n.unlinked {
            bail!(error(libc::ESTALE));
        }
        let truncate = flags.0 & libc::O_TRUNC != 0;
        let write = create || truncate || flags.0 & libc::O_ACCMODE != libc::O_RDONLY;
        let recreate = create
            && self.uploads.is_some()
            && office_lock(&n.path)
            && self.cache.deleting(&n.path)?;
        if recreate {
            self.writable()?;
            // Reject an already claimed delete before reserving disk space.
            // recreate_lock checks again in the transaction for claim races.
            ensure!(self.cache.delete_ready(&n.path)?, error(libc::EBUSY));
            if let Some(shared) = &self.shared {
                shared.guard_mutation(self.cache.relative(&n.path)?, false)?;
            }
        } else if write {
            self.ordinary_write(n, false)?;
        }
        let writer = write.then(|| n.edit());
        let sending = writer.as_ref().is_some_and(|w| w.transfer.is_some());
        let mut guard = n.live.lock();
        let native = self.local.path(&n.path)?;
        if write && native.is_none() && self.uploads.is_none() {
            ensure!(!self.drive.disconnected(), error(libc::ENETDOWN));
        }
        // Hold admission through installation and truncation. A second
        // check after installing an empty edit could strand that edit.
        let _opening = (create || truncate)
            .then(|| self.cache.reserve_save(4096))
            .transpose()?;
        if write && native.is_none() && self.cache.move_view(&n.path)?.is_some() {
            bail!(error(libc::EBUSY));
        }
        if write && native.is_none() && self.uploads.is_none() {
            self.cache.require_parent(&n.path)?;
        }
        if write
            && !sending
            && native.is_none()
            && self.cache.unsynced(&n.path)?.is_some()
            && (self.uploads.is_none() || self.cache.queued(&n.path)?.is_none())
        {
            bail!(error(libc::EBUSY));
        }
        let acquire = |item: Option<&Item>| {
            if sending {
                // The first mutation forks these bytes in modify().
                return self
                    .cache
                    .open_reader(&n.path, item)?
                    .context("Missing active upload");
            }
            if let Some(file) = self.cache.cached(&n.path, item, true)? {
                return Ok(file);
            }
            let recent = self.reads.recent();
            if !truncate && caller.is_some_and(|(ino, pid)| recent.blocked(ino, pid)) {
                bail!(error(libc::ECANCELED));
            }
            let result = self.cache.stage_checked(
                &*self.drive,
                &n.path,
                item,
                truncate,
                crate::cache::Admission::WritableOpen,
                &|| Ok(()),
            );
            if let Some((ino, pid)) = caller {
                recent.record(ino, pid, &result);
            }
            self.cache.install(&n.path, item, truncate, result?)
        };
        if let Some(l) = guard.as_mut() {
            if create {
                bail!(error(libc::EEXIST));
            }
            if write && (l.writer || l.failed) {
                bail!(error(libc::EBUSY));
            }
            // An existing reader must see subsequent writes through the same file.
            // Keep its window intact if downloading the full version fails.
            if write && let Contents::Ranged(item, _) = &l.contents {
                let file = acquire(Some(item))?;
                l.contents = Contents::Complete(file.into());
                l.refresh = None;
            }
        } else {
            // During reconnect, open from the existing view, including
            // journal overlays. Remote mutations keep their normal checks.
            let reconnecting = self.shared.is_none() && self.reconnecting();
            let parent_id = if create && native.is_none() {
                self.cache
                    .observed_parent(&self.cache.lookup.lock(), &n.path)?
            } else {
                None
            };
            let item = match self.item(n, reconnecting) {
                Err(err) if !write && !reconnecting && self.can_retry_cached(&err) => {
                    self.item(n, true)?
                }
                result => result?,
            };
            if create && item.is_some() {
                bail!(error(libc::EEXIST));
            }
            if create && reconnecting && native.is_none() {
                self.cache.require_cached_parent(&n.path)?;
            }
            if !create && item.is_none() {
                bail!(error(libc::ENOENT));
            }
            if item.as_ref().is_some_and(|i| i.folder) {
                bail!(error(libc::EISDIR));
            }
            let mut watch = item
                .as_ref()
                .filter(|_| {
                    !write && native.is_none() && self.delta.is_some() && self.pin_queue.enabled()
                })
                .and_then(|item| {
                    Some(ReadWatch {
                        version: item.version.clone()?,
                        size: item.size,
                        delivered: Default::default(),
                        completed: None,
                        _ranged: None,
                    })
                });
            let contents = if recreate {
                ensure!(native.is_none(), error(libc::EBUSY));
                let tmp = self
                    .cache
                    .stage_for(&*self.drive, &n.path, None, true, true)?;
                Contents::Complete(self.cache.recreate_lock(&n.path, tmp)?.into())
            } else if let Some(path) = &native {
                use std::os::unix::fs::OpenOptionsExt;
                let file = File::options()
                    .read(true)
                    .write(self.write)
                    .create_new(create)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(path)?;
                Contents::Complete(file.into())
            } else if create && write {
                let staged = if self.uploads.is_some() {
                    measure("stage_creation", || self.cache.stage_creation())?
                } else {
                    self.cache
                        .stage_for(&*self.drive, &n.path, None, truncate, true)?
                };
                Contents::Complete(Arc::new(self.cache.install_checked(
                    &n.path,
                    None,
                    truncate,
                    staged,
                    parent_id.as_deref(),
                )?))
            } else if write {
                Contents::Complete(Arc::new(acquire(item.as_ref())?))
            } else if let Some(file) = self.cache.open_reader(&n.path, item.as_ref())? {
                Contents::Complete(file.into())
            } else {
                if let Some(watch) = &mut watch {
                    watch._ranged = Some(self.cache.range_readers.watch(&watch.version.id));
                }
                Contents::Ranged(item.ok_or_else(|| error(libc::ENOENT))?, Window::default())
            };
            *guard = Some(Live {
                rewritten: None,
                last_save: None,
                native: native.is_some(),
                check_pin: matches!(contents, Contents::Ranged(..)),
                retry_until: None,
                refresh: n.refresh.lock().upgrade(),
                watch,
                next_copy: None,
                refresh_on_close: false,
                installed_update: false,
                contents,
                refs: 0,
                writer: false,
                dirty: create,
                failed: false,
                upload_failed: false,
                upload_deferred: false,
                working: None,
            });
        }
        let live = guard.as_mut().unwrap();
        if truncate && let Err(e) = self.modify(n, live, true, None, |f| f.set_len(0)) {
            // No writer handle will be issued, so finish cannot reset a
            // pre-mutation failure for readers that keep this inode alive.
            if !live.dirty {
                live.failed = false;
            }
            if live.refs == 0 {
                *guard = None;
                if native.is_none() {
                    self.cache.release(&n.path)?;
                }
            }
            return Err(e);
        }
        // An earlier reader may have fallen back to ranges under pressure.
        // Let a new open try again even if that reader is still streaming.
        if !write
            && !live.check_pin
            && let Contents::Ranged(item, _) = &live.contents
            && self.cache.video(&n.path, item)
        {
            live.check_pin = true;
        }
        live.refs += 1;
        if write {
            live.watch = None;
            live.next_copy = None;
            live.refresh_on_close = false;
        }
        live.writer |= write;
        if create
            && !live.native
            && office_lock(&n.path)
            && let Some(uploads) = &self.uploads
        {
            uploads.office_changed(
                &n.path,
                if recreate {
                    OfficeLock::Recreated
                } else {
                    OfficeLock::Created
                },
            );
        }
        Ok(if write { WRITER } else { self.reads.handle() })
    }

    fn modify(
        &self,
        n: &Node,
        live: &mut Live,
        truncate: bool,
        bytes: Option<u64>,
        op: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<()> {
        self.writable()?;
        if live.failed {
            bail!(error(libc::EIO));
        }
        let Contents::Complete(file) = &mut live.contents else {
            bail!(error(libc::EBADF));
        };
        // Reject before changing a clean copy. If a later chunk fails,
        // flush/release must never publish a prefix as a successful save.
        let _reservation = match bytes.map(|n| self.cache.reserve_save(n)).transpose() {
            Ok(guard) => guard,
            Err(err) => {
                if !live.native {
                    live.failed = true;
                    if live.dirty && live.working.is_none() {
                        self.cache.interrupt(&n.path)?;
                    }
                }
                return Err(err);
            }
        };
        if live.native {
            op(file)?;
            live.dirty = true;
            return Ok(());
        }
        if !live.dirty {
            if self.uploads.is_some()
                && let Some((copy, tmp)) = self
                    .cache
                    .working_copy(&n.path, truncate)
                    .inspect_err(|_| live.failed = true)?
            {
                let previous = std::mem::replace(file, copy.into());
                live.working = Some((tmp, previous));
            } else {
                self.cache
                    .start_edit(&n.path)
                    .inspect_err(|_| live.failed = true)?;
            }
            live.dirty = true;
        }
        if let Err(err) = op(file) {
            live.failed = true;
            if live.working.is_none() {
                self.cache.interrupt(&n.path)?;
            }
            return Err(err.into());
        }
        Ok(())
    }

    // Caller holds either the inode's writer lock or the exclusive namespace.
    fn commit(&self, n: &Node, guard: &mut MutexGuard<'_, Option<Live>>) -> Result<()> {
        self.commit_edit(n, guard, None)
    }

    fn commit_edit(
        &self,
        n: &Node,
        guard: &mut MutexGuard<'_, Option<Live>>,
        transfer: Option<&mut UploadSlot>,
    ) -> Result<()> {
        let Some(live) = guard.as_mut() else {
            return Ok(());
        };
        if live.failed {
            bail!(error(libc::EIO));
        }
        if live.dirty {
            live.rewritten = None;
            if live.native {
                let Contents::Complete(file) = &live.contents else {
                    unreachable!()
                };
                file.sync_all()?;
                live.dirty = false;
                return Ok(());
            }
            let result = if let Some(uploads) = &self.uploads {
                let Contents::Complete(file) = &live.contents else {
                    bail!(error(libc::EBADF));
                };
                // The writer's reference keeps the file open. Leave dirty set
                // so an earlier upload timer cannot race this commit. Reacquire
                // live before scheduling the new timer and clearing dirty.
                let file = file.clone();
                let (working, previous) = live.working.take().unzip();
                let retain = matches!(transfer, Some(UploadSlot::Sending));
                let result = MutexGuard::unlocked(guard, || {
                    if previous.is_none() && transfer.is_none() {
                        return self.cache.enqueue(&n.path, &file, working);
                    }
                    if let Some(blob) = self.cache.enqueue_revision(
                        &n.path,
                        &file,
                        working,
                        previous.as_deref(),
                        retain,
                    )? {
                        *transfer.expect("retained only during transfer") =
                            UploadSlot::Edited(blob);
                    }
                    Ok(())
                });
                if result.is_err()
                    && let Some(previous) = previous
                {
                    let live = guard.as_mut().unwrap();
                    live.contents = Contents::Complete(previous);
                    live.dirty = false;
                }
                result.map(|_| {
                    let live = guard.as_mut().unwrap();
                    let previous = live.last_save.replace(Instant::now());
                    uploads.save(&n.path, previous, std::mem::take(&mut live.upload_deferred));
                })
            } else {
                self.cache.upload(&*self.drive, &n.path).map(|_| {
                    *self.parent(n).listing.lock() = None;
                })
            };
            let live = guard.as_mut().unwrap();
            result.inspect_err(|e| {
                live.failed = true;
                eprintln!("Saved unsynced edit for {:?}: {e:#}", n.path);
            })?;
            live.dirty = false;
        }
        Ok(())
    }

    fn finish(&self, n: &Node, fh: FileHandle, release: bool) -> Result<()> {
        let mut writer = (fh == WRITER).then(|| n.edit());
        let mut guard = n.live.lock();
        if guard.is_none() {
            bail!(error(libc::EBADF));
        }
        let result = if fh == WRITER {
            self.commit_edit(
                n,
                &mut guard,
                writer.as_mut().and_then(|w| w.transfer.as_deref_mut()),
            )
        } else {
            Ok(())
        };
        if release {
            let live = guard.as_mut().unwrap();
            live.refs -= 1;
            n.released.notify_all();
            if fh == WRITER {
                live.writer = false;
                live.rewritten = None;
                if live.last_save.take().is_some()
                    && !n.unlinked
                    && let Some(uploads) = &self.uploads
                {
                    uploads.writer_closed(&n.path);
                }
                if live.failed
                    && let Some((_, previous)) = live.working.take()
                {
                    live.contents = Contents::Complete(previous);
                    live.dirty = false;
                }
                // Once the writer is gone the worker can safely transfer
                // the queued blob even if readers retain a failed revision.
                if live.failed
                    && live.upload_deferred
                    && !n.unlinked
                    && let Some(uploads) = &self.uploads
                {
                    uploads.schedule(&n.path);
                }
                // A denial before the first mutation belongs to this writer.
                // Readers still hold the unchanged copy and must not prevent
                // a fresh writer from retrying once space is available.
                if !live.dirty {
                    live.failed = false;
                    live.upload_failed = false;
                }
                live.upload_deferred = false;
            }
            if live.refs == 0 {
                let native = live.native;
                let deferred = live.refresh_on_close;
                let mut published = live.installed_update;
                if !n.unlinked && !native {
                    if let Some(watch) = live.watch.take()
                        && let Some(when) = watch.completed
                    {
                        self.pin_queue.remember(&n.path, watch.version, when);
                    }
                    if let Some(next) = live.next_copy.take()
                        && next.path == n.path
                    {
                        match self.cache.publish_after_read(&next) {
                            Ok(true) => {
                                published = true;
                                self.pin_queue.refreshed(&n.path, &next.item);
                            }
                            Ok(false) => {}
                            Err(_) => event!("discarded superseded background download"),
                        }
                    }
                }
                if !n.unlinked
                    && let Contents::Ranged(_, window) = &mut live.contents
                {
                    self.reads.finish_download(window);
                }
                *guard = None;
                if !n.unlinked && !native {
                    self.cache.release_handle(&n.path)?;
                    self.cache.evict_after_update(published)?;
                    if deferred {
                        self.pin_queue
                            .changed_files(&std::collections::HashSet::from([split(&n.path)
                                .0
                                .to_owned()]));
                    }
                }
            }
        }
        result
    }

    // Linux permits two distinct spellings that resolve to one OneDrive
    // name. Leave exact replacements and the source's own casing change
    // to the normal rename checks. Include titles not yet on the server.
    fn check_rename_case(&self, src: &Node, dst: &Node) -> Result<()> {
        let (dir, name) = split(&dst.path);
        let (origin, old) = split(&src.path);
        let clashes = |other: &str| {
            other != name
                && !(origin == dir && other == old)
                && if name.is_ascii() && other.is_ascii() {
                    other.eq_ignore_ascii_case(name)
                } else {
                    caseless::default_caseless_match_str(other, name)
                }
        };
        self.with_listing(
            &self.parent(dst),
            self.reconnecting(),
            |items| -> Result<()> {
                for other in items.keys().filter(|other| clashes(other)) {
                    let path = format!("{}/{other}", dir.trim_end_matches('/'));
                    if !matches!(
                        self.cache.move_view(&path)?,
                        Some(crate::moves::View::Hidden)
                    ) && !self.cache.deleting(&path)?
                    {
                        bail!(error(libc::EEXIST));
                    }
                }
                self.cache.check_pending_names(dir, clashes)
            },
        )?
    }

    // Called under the exclusive namespace. A closed new file can take
    // over the destination while its previous contents are on the wire.
    // Other mutations retain the ordinary wait and identity recheck.
    fn replace_upload(&self, src: &Node, dst: &Node) -> Result<bool> {
        let Some(uploads) = &self.uploads else {
            return Ok(false);
        };
        let (from, to) = (src.path.as_str(), dst.path.as_str());
        if matches!(*dst.upload.lock(), UploadSlot::Idle)
            || src.ino == dst.ino
            || split(from).0 != split(to).0
            || src.writer.try_lock().is_none()
            || src.live.lock().is_some()
            || dst.live.lock().as_ref().is_some_and(|l| {
                l.writer || l.failed || l.dirty || !matches!(l.contents, Contents::Complete(_))
            })
            || self.local.path(from)?.is_some()
            || self.local.path(to)?.is_some()
            || self.local.contains_root(from)
            || self.local.contains_root(to)
            || !self
                .cache
                .queued(from)?
                .is_some_and(|e| e.version.is_none() && e.state == "queued")
        {
            return Ok(false);
        }
        for n in [src, dst] {
            if self.trash_probe(n)
                || self.cache.timestamp(&n.path)?.is_some()
                || self.cache.move_view(&n.path)?.is_some()
                || self.cache.rename_destination(&n.path)?.is_some()
            {
                return Ok(false);
            }
            self.ordinary_write(n, true)?;
        }
        self.check_rename_case(src, dst)?;
        let mut slot = dst.upload.lock();
        if matches!(*slot, UploadSlot::Idle) {
            return Ok(false);
        }
        let Some(blob) = self.cache.replace_upload(from, to)? else {
            return Ok(false);
        };
        // The worker needs only the original blob until the request ends.
        // Subsequent replacements retire the intervening local revisions.
        // Readers keep their descriptors even after those names are gone.
        let retired = match std::mem::take(&mut *slot) {
            UploadSlot::Sending => {
                *slot = UploadSlot::Replaced(blob);
                None
            }
            UploadSlot::Edited(original) | UploadSlot::Replaced(original) => {
                *slot = UploadSlot::Replaced(original);
                Some(blob)
            }
            UploadSlot::Idle => unreachable!(),
        };
        // Keep both the writer and the active request on the new inode.
        let mut index = self.lock_index();
        index.relocate(to, None);
        index.relocate_with_writer(from, Some(to), Some(dst));
        drop(index);
        uploads.forget_lock(from);
        uploads.schedule(to);
        uploads.renamed(from, to);
        drop(slot);
        if let Some(blob) = retired {
            self.cache.cleanup_superseded(blob);
        }
        event!("replacement queued during destination upload");
        Ok(true)
    }

    /// Linux may queue RELEASE after close() has returned. Give queued closes
    /// a chance to finish, then resolve both names again under the write lock.
    /// Never retry a remote operation on the basis of a busy response.
    fn change_name(
        &self,
        source: Option<(INodeNo, &OsStr, RenameFlags)>,
        parent: INodeNo,
        name: &OsStr,
    ) -> Result<()> {
        self.writable()?;
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut waited_for_parent = false;
        let mut waiting_on = None;
        'retry: loop {
            let namespace = measure("namespace_write", || self.namespace.write());
            let dst = self.child(parent, name)?;
            let src = source
                .map(|(p, s, flags)| self.child(p, s).map(|node| (node, flags)))
                .transpose()?;
            // Do not apply a delayed rename or unlink to a replacement inode.
            let identities = (src.as_ref().map(|(n, _)| n.ino), dst.ino);
            if waiting_on.is_some_and(|previous| previous != identities) {
                bail!(error(libc::ESTALE));
            }
            // Rename and unlink arrive by name, even for the virtual inode.
            // Check before a write-back move can claim an apparently free name.
            for n in std::iter::once(&dst).chain(src.as_ref().map(|(n, _)| n)) {
                // A worker may be waiting on the network. Let unrelated
                // names proceed, then resolve both inodes again. Once free,
                // the exclusive namespace prevents another worker starting.
                if n.writer.try_lock().is_none() {
                    if n.ino == dst.ino
                        && !waited_for_parent
                        && let Some((source, flags)) = &src
                        && flags.is_empty()
                        && self.replace_upload(source, &dst)?
                    {
                        return Ok(());
                    }
                    waiting_on = Some(identities);
                    drop(namespace);
                    if src.is_some() {
                        let wait = if n.ino == dst.ino {
                            "rename_destination"
                        } else {
                            "rename_source"
                        };
                        measure(wait, || drop(n.writer.lock()));
                    } else {
                        drop(n.writer.lock());
                    }
                    continue 'retry;
                }
                self.ordinary_write(n, true)?;
                if self.trash_probe(n) && self.visible_attr(n, false)?.is_none() {
                    bail!(error(libc::EPERM));
                }
            }
            if let Some((n, flags)) = &src
                && n.ino != dst.ino
                && (*flags - RenameFlags::RENAME_NOREPLACE).is_empty()
                && self.local.path(&n.path)?.is_none()
                && self.local.path(&dst.path)?.is_none()
            {
                self.check_rename_case(n, &dst)?;
            }
            if let Some(uploads) = &self.uploads {
                // A move or delete must use the validator from the PATCH.
                // Advance a dependent timestamp without holding the namespace.
                let mut pending = None;
                for n in std::iter::once(&dst).chain(src.as_ref().map(|(n, _)| n)) {
                    if self.cache.queued_time(&n.path)?.is_some() {
                        pending = Some(n.path.clone());
                        break;
                    }
                }
                if let Some(path) = pending {
                    waiting_on = Some(identities);
                    drop(namespace);
                    measure("queued_timestamp", || uploads.wait_for_folder(&path));
                    ensure!(self.cache.timestamp(&path)?.is_none(), error(libc::EBUSY));
                    continue;
                }
                let target = self.cache.rename_destination(&dst.path)?;
                let origin = match &src {
                    Some((n, _)) => self.cache.rename_destination(&n.path)?,
                    None => None,
                };
                if let Some(path) = target.or(origin) {
                    // A worker already past its namespace check may have
                    // sent the PATCH. Only fold names before that boundary.
                    if let Some((n, flags)) = &src
                        && path == n.path
                        && (*flags - RenameFlags::RENAME_NOREPLACE).is_empty()
                        && split(&path).0 == split(&dst.path).0
                        && self.local.path(&dst.path)?.is_none()
                        && !self.local.contains_root(&dst.path)
                        && dst.live.lock().is_none()
                        && self.cache.move_view(&dst.path)?.is_none()
                        && self.lookup_item(&dst)?.is_none()
                        && !uploads.running(&path)
                        && self.cache.retarget_rename(&path, &dst.path)?
                    {
                        let mut index = self.lock_index();
                        index.relocate(&dst.path, None);
                        index.relocate(&path, Some(&dst.path));
                        uploads.forget_lock(&path);
                        uploads.schedule(&dst.path);
                        uploads.renamed(&path, &dst.path);
                        return Ok(());
                    }
                    waiting_on = Some(identities);
                    drop(namespace);
                    self.wait_for_rename(uploads, &path)?;
                    continue;
                }
            }
            let blocker = if dst.live.lock().as_ref().is_some_and(|l| l.writer) {
                Some(dst.clone())
            } else {
                let index = self.lock_index();
                index.open_descendant(&dst.path).or_else(|| {
                    src.as_ref()
                        .and_then(|(n, _)| index.open_descendant(&n.path))
                })
            };
            let Some(blocker) = blocker else {
                let Some((src, mut flags)) = src else {
                    self.unlink_file(&dst)?;
                    if office_lock(&dst.path)
                        && let Some(uploads) = &self.uploads
                    {
                        uploads.office_changed(&dst.path, OfficeLock::Removed);
                    }
                    return Ok(());
                };
                if waited_for_parent {
                    // Merging an existing remote folder may have revealed an
                    // occupant the caller never saw. Never replace it implicitly.
                    flags |= RenameFlags::RENAME_NOREPLACE;
                }
                let renamed = || {
                    if let Some(uploads) = &self.uploads {
                        uploads.renamed(&src.path, &dst.path);
                    }
                };
                if self.try_local_move(&src, &dst, flags)? {
                    renamed();
                    return Ok(());
                }
                if self.drive.offline() || self.drive.disconnected() {
                    bail!(error(libc::ENETDOWN));
                }
                let dir = split(&dst.path).0;
                if !waited_for_parent
                    && let Some(uploads) = &self.uploads
                    && self.cache.pending_folder(dir)?
                {
                    if uploads.reconnecting() {
                        bail!(error(libc::ENETDOWN));
                    }
                    // The worker needs the namespace to publish the new folder.
                    // Re-resolve both names and check all guards after waiting.
                    drop(namespace);
                    event!("rename waiting for destination folder");
                    measure("queued_folder", || uploads.wait_for_folder(dir));
                    waited_for_parent = true;
                    continue;
                }
                self.move_remote(&src, &dst, flags)?;
                renamed();
                return Ok(());
            };
            if Instant::now() >= deadline {
                event!("namespace change blocked by open handle");
                bail!(error(libc::EBUSY));
            }
            let mut live = blocker.live.lock();
            drop(namespace);
            measure("handle_release", || {
                blocker.released.wait_until(&mut live, deadline)
            });
        }
    }

    /// An open source follows the rename. A reader of an overwritten or
    /// removed file needs a complete snapshot before its remote ID goes away.
    fn mutation_item(&self, n: &Node, removing: bool) -> Result<Option<Item>> {
        self.prepare_mutation(n, removing, false)
    }

    fn prepare_mutation(&self, n: &Node, removing: bool, local_save: bool) -> Result<Option<Item>> {
        let mut guard = n.live.lock();
        if let Some(live) = guard.as_mut() {
            if live.failed || (removing && live.writer) {
                bail!(error(libc::EBUSY));
            }
            if live.dirty {
                self.commit(n, &mut guard)?;
            }
        }
        // Moving an existing remote item or deleting it must follow its
        // queued edits. A new temporary file takes the local fast path below.
        if let Some(uploads) = &self.uploads
            && let Some(entry) = self.cache.queued(&n.path)?
        {
            if self.drive.offline() || uploads.reconnecting() {
                bail!(error(libc::ENETDOWN));
            }
            if entry.state == "locked" || uploads.waiting_on_lock(&n.path) {
                bail!(error(libc::EBUSY));
            }
            crate::writeback::with_queue_retry(|| {
                let item = self.cache.transfer(&*self.drive, &n.path)?;
                self.cache.publish_upload(&n.path, &item, guard.is_some())
            })
            .inspect_err(|err| {
                if let Some(deferred) = err.downcast_ref::<crate::drive::UploadDeferred>() {
                    uploads.reconnect(&n.path, deferred.0);
                } else if let Some(lock) = err.downcast_ref::<crate::drive::UploadLocked>() {
                    uploads.foreground_locked(&n.path, lock.0);
                }
            })?;
            uploads.forget_lock(&n.path);
            *self.parent(n).listing.lock() = None;
        }
        self.cache.require_clean(&n.path)?;
        let Some(live) = guard.as_mut() else {
            // A local replacement journals the observed version and the
            // worker checks it again before uploading the saved bytes.
            let browse = local_save && self.shared.is_none() && self.reconnecting();
            return self.item(n, browse);
        };
        if let Contents::Ranged(item, _) = &live.contents {
            if !removing {
                return Ok(Some(item.clone()));
            }
            // Preserve the old reader without downloading under the
            // exclusive namespace lock during a reconnect.
            let file = if self.reconnecting() {
                self.cache
                    .cached(&n.path, Some(item), true)?
                    .ok_or_else(|| error(libc::ENETDOWN))?
            } else {
                self.cache
                    .acquire(&*self.drive, &n.path, Some(item), false, true)?
            };
            live.contents = Contents::Complete(file.into());
        }
        let Contents::Complete(file) = &live.contents else {
            unreachable!()
        };
        let mut item = Item::local(file)?;
        item.version = Some(self.cache.pinned(&n.path)?.0);
        Ok(Some(item))
    }

    fn move_new_save(
        &self,
        src: &Node,
        dst: &Node,
        flags: RenameFlags,
        uploads: &WriteBack,
    ) -> Result<bool> {
        // Editors may rename before closing their writable handle.
        self.commit(src, &mut src.live.lock())?;
        let (from, to) = (src.path.as_str(), dst.path.as_str());
        if !self
            .cache
            .queued(from)?
            .is_some_and(|e| e.version.is_none())
        {
            return Ok(false);
        }
        let no_replace = flags.contains(RenameFlags::RENAME_NOREPLACE);
        let target = if let Some(previous) = self.cache.queued(to)? {
            if no_replace {
                bail!(error(libc::EEXIST));
            }
            previous.version
        } else if let Some(item) = self.prepare_mutation(dst, true, true)? {
            if no_replace {
                bail!(error(libc::EEXIST));
            }
            if item.folder {
                bail!(error(libc::EISDIR));
            }
            Some(item.version.context("Missing target version")?)
        } else {
            None
        };
        if target.is_none() && uploads.reconnecting() {
            self.cache.require_cached_parent(to)?;
        }
        self.cache.retarget(from, to, target.as_ref())?;
        uploads.forget_lock(from);
        let mut index = self.lock_index();
        index.relocate(to, None);
        index.relocate(from, Some(to));
        uploads.save(to, None, false);
        Ok(true)
    }

    fn try_local_move(&self, src: &Node, dst: &Node, flags: RenameFlags) -> Result<bool> {
        if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            bail!(error(libc::EOPNOTSUPP));
        }
        if src.ino == dst.ino {
            if flags.contains(RenameFlags::RENAME_NOREPLACE) {
                bail!(error(libc::EEXIST));
            }
            return Ok(true);
        }
        let (from, to) = (src.path.as_str(), dst.path.as_str());
        if to.starts_with(&format!("{from}/")) || from.starts_with(&format!("{to}/")) {
            bail!(error(libc::EINVAL));
        }
        if self.local.contains_root(from) || self.local.contains_root(to) {
            bail!(error(libc::EBUSY));
        }
        match (self.local.path(from)?, self.local.path(to)?) {
            (Some(a), Some(b)) => {
                use rustix::fs::{CWD, renameat_with};
                let flag = if flags.contains(RenameFlags::RENAME_NOREPLACE) {
                    rustix::fs::RenameFlags::NOREPLACE
                } else {
                    rustix::fs::RenameFlags::empty()
                };
                renameat_with(CWD, a, CWD, b, flag).map_err(io::Error::from)?;
                let mut index = self.lock_index();
                index.relocate(to, None);
                index.relocate(from, Some(to));
                return Ok(true);
            }
            (None, None) => {}
            _ => bail!(error(libc::EXDEV)),
        }
        if let Some(uploads) = &self.uploads {
            if self.move_new_save(src, dst, flags, uploads)? {
                return Ok(true);
            }
            if uploads.reconnecting() {
                bail!(error(libc::ENETDOWN));
            }
            // A plain file move can return as soon as SQLite owns it.
            // Replacements need a complete source and both versions.
            // Handle them below after preserving any open readers.
            if !self.drive.offline()
                && !src.live.lock().as_ref().is_some_and(|l| l.writer)
                && dst.live.lock().is_none()
                && (split(from).0 == split(to).0 || self.cache.unsynced(from)?.is_none())
                && let Some(item) = self.mutation_item(src, false)?
                && !item.folder
            {
                if self.lookup_item(dst)?.is_some() {
                    if flags.contains(RenameFlags::RENAME_NOREPLACE) {
                        bail!(error(libc::EEXIST));
                    }
                    return Ok(false);
                }
                self.cache.require_clean(to)?;
                let parent = self
                    .lookup_item(&self.parent(dst))?
                    .filter(|item| item.folder)
                    .ok_or_else(|| error(libc::ENOTDIR))?;
                self.cache.queue_move(
                    from,
                    to,
                    &item,
                    parent.version.as_ref().map(|v| v.id.as_str()),
                )?;
                self.publish_queued_move(from, to, uploads);
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn publish_queued_move(&self, from: &str, to: &str, uploads: &WriteBack) {
        let mut index = self.lock_index();
        index.relocate(to, None);
        index.relocate(from, Some(to));
        drop(index);
        if split(from).0 == split(to).0 {
            uploads.schedule(to);
        } else {
            uploads.schedule_move(to);
        }
    }

    fn move_remote(&self, src: &Node, dst: &Node, flags: RenameFlags) -> Result<()> {
        let (from, to) = (src.path.as_str(), dst.path.as_str());
        self.cache.require_parent(to)?;
        let source = self
            .mutation_item(src, false)?
            .ok_or_else(|| error(libc::ENOENT))?;
        if source.folder && self.local.rules.matches(self.cache.relative(to)?) {
            bail!(error(libc::EXDEV));
        }
        let old = source.version.as_ref().context("Missing source version")?;
        let destination = self.mutation_item(dst, true)?;
        let mut temporary_pin = false;
        let replacement = if let Some(target) = &destination {
            if flags.contains(RenameFlags::RENAME_NOREPLACE) {
                bail!(error(libc::EEXIST));
            }
            if target.folder || source.folder {
                bail!(error(match (source.folder, target.folder) {
                    (true, true) => libc::EOPNOTSUPP,
                    (true, false) => libc::ENOTDIR,
                    _ => libc::EISDIR,
                }));
            }
            let target = target.version.as_ref().context("Missing target version")?;
            // An open writer can keep editing this inode after rename.
            // It needs the new remote version before its next save.
            let queue = {
                let live = src.live.lock();
                temporary_pin = live.is_none();
                self.uploads
                    .as_ref()
                    .filter(|_| !live.as_ref().is_some_and(|l| l.writer))
            };
            let file = self
                .cache
                .acquire(&*self.drive, from, Some(&source), false, true)?;
            if let Some(live) = src.live.lock().as_mut() {
                live.contents = Contents::Complete(file.into());
            }
            if let Some(uploads) = queue {
                if let Err(err) =
                    self.cache
                        .queue_replacement(from, to, &source, target, temporary_pin)
                {
                    if temporary_pin {
                        self.cache.release_handle(from)?;
                    }
                    return Err(err);
                }
                self.publish_queued_move(from, to, uploads);
                return Ok(());
            }
            let (pinned, contents) = self.cache.pinned(from)?;
            ensure!(&pinned == old, "Source cache version mismatch");
            Some((target, contents))
        } else {
            None
        };
        self.cache.invalidate(from)?;
        self.cache.invalidate(to)?;
        let source_path = self.cache.relative(from)?;
        let destination_path = self.cache.relative(to)?;
        let moved = measure("remote_rename", || {
            if source.folder {
                self.drive.rename_folder(source_path, destination_path, old)
            } else {
                self.drive.rename(
                    source_path,
                    destination_path,
                    old,
                    replacement
                        .as_ref()
                        .map(|(target, contents)| Replacement { target, contents }),
                )
            }
        });
        // A transport error can also mean a lost response after a successful move.
        *self.parent(src).listing.lock() = None;
        *self.parent(dst).listing.lock() = None;
        if temporary_pin && moved.is_err() {
            self.cache.release(from)?;
        }
        let moved = moved?;
        let new = moved.version.as_ref().context("Missing moved version")?;
        let updated = self.cache.moved(from, to, old, new, &moved);
        if let Some(live) = src.live.lock().as_mut() {
            if updated.is_err() {
                live.failed = true;
            }
            if let Contents::Ranged(item, _) = &mut live.contents {
                *item = moved;
            }
        }
        {
            let mut index = self.lock_index();
            index.relocate(to, None);
            index.relocate(from, Some(to));
        }
        updated?;
        if temporary_pin {
            self.cache.release(to)?;
        }
        event!("rename committed replacement={}", destination.is_some());
        Ok(())
    }

    // Bind a delete to the version in the local listing. Never refresh an
    // expired listing just to pick a newer target for a destructive request.
    fn delete_target(&self, n: &Node) -> Result<Item> {
        let parent = self.parent(n);
        let name = split(&n.path).1;
        let cached = parent.listing.lock();
        let item = if let Some((_, listing)) = cached.as_ref() {
            listing.get(name).cloned()
        } else {
            self.cache
                .browse_snapshot(&parent.path)?
                .and_then(|mut snapshot| snapshot.items.remove(name))
        };
        item.ok_or_else(|| error(libc::ESTALE))
    }

    fn queue_delete(&self, uploads: &WriteBack, n: &Node, item: &Item) -> Result<()> {
        let version = item.version.as_ref().context("Missing delete version")?;
        self.cache.queue_delete_with_size(
            &n.path,
            item.folder,
            version,
            (!item.folder).then_some(item.size),
        )?;
        self.lock_index().relocate(&n.path, None);
        // Only schedule leaves. Otherwise the upload scheduler would give
        // a directory priority over its children, as it does for mkdir.
        if !item.folder && office_lock(&n.path) {
            // Calc unlinks and recreates its lock around an XLSX save.
            uploads.schedule(&n.path);
        } else if !item.folder || self.cache.delete_ready(&n.path)? {
            uploads.schedule_delete(&n.path);
        }
        Ok(())
    }

    fn unlink_file(&self, n: &Node) -> Result<()> {
        if let Some(path) = self.local.path(&n.path)? {
            std::fs::remove_file(path)?;
            self.lock_index().relocate(&n.path, None);
            return Ok(());
        }
        if let Some(uploads) = &self.uploads
            && office_lock(&n.path)
            // Detached complete readers retain their own open descriptor.
            && n.live.lock().as_ref().is_none_or(|l| !l.writer && !l.dirty && matches!(l.contents,Contents::Complete(_)))
            && self.cache.unlink_queued_lock(&n.path)?
        {
            // A replacement still targets the same ID. Keep any 423
            // deadline through both the delete and a subsequent recreation.
            self.lock_index().relocate(&n.path, None);
            uploads.schedule(&n.path);
            return Ok(());
        }
        if let Some(uploads) = &self.uploads
            && self.cache.cancel_creation(&n.path)?
        {
            uploads.forget_lock(&n.path);
            self.lock_index().relocate(&n.path, None);
            return Ok(());
        }
        if let Some(uploads) = &self.uploads
            && office_lock(&n.path)
            && n.live.lock().as_ref().is_some_and(|l| {
                !l.writer && !l.dirty && matches!(l.contents, Contents::Complete(_))
            })
        {
            self.cache.require_clean(&n.path)?;
            let version = self.cache.cached_version(&n.path)?;
            self.cache.queue_delete(&n.path, false, &version)?;
            self.lock_index().relocate(&n.path, None);
            uploads.schedule(&n.path);
            return Ok(());
        }
        if let Some(uploads) = &self.uploads
            && n.live.lock().is_none()
            && self.cache.queued(&n.path)?.is_none()
        {
            self.cache.require_clean(&n.path)?;
            let item = self.delete_target(n)?;
            if item.folder {
                bail!(error(libc::EISDIR));
            }
            return self.queue_delete(uploads, n, &item);
        }
        if self.drive.offline() || self.drive.disconnected() {
            bail!(error(libc::ENETDOWN));
        }
        let item = self
            .mutation_item(n, true)?
            .ok_or_else(|| error(libc::ENOENT))?;
        if item.folder {
            bail!(error(libc::EISDIR));
        }
        if let Some(uploads) = &self.uploads {
            return self.queue_delete(uploads, n, &item);
        }
        let version = item.version.as_ref().context("Missing file version")?;
        self.cache.invalidate(&n.path)?;
        let removed = self
            .drive
            .remove_file(self.cache.relative(&n.path)?, version);
        let parent = self.parent(n);
        if let Some(refresh) = &self.refresh {
            refresh.queue.after_unlink(&parent);
        } else {
            parent.invalidations.fetch_add(1, Ordering::Relaxed);
        }
        *parent.listing.lock() = None;
        removed?;
        self.cache.completed_size(
            &self.cache.db.lock(),
            "delete",
            &n.path,
            None,
            Some(item.size),
        );
        self.lock_index().relocate(&n.path, None);
        self.cache.discard(&n.path)?;
        event!("unlink committed");
        Ok(())
    }

    fn set_modified(&self, n: &Node, time: SystemTime) -> Result<Option<FileAttr>> {
        if n.unlinked {
            bail!(error(libc::ESTALE));
        }
        if let Some(path) = self.local.path(&n.path)? {
            use std::os::unix::fs::OpenOptionsExt;
            File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?
                .set_modified(time)?;
            return Ok(None);
        }
        // Only a timestamp worker can share this path. Recheck under
        // live so publication cannot race the version check or timer.
        let (_writer, mut guard) = if let Some(writer) = n.writer.try_lock() {
            (Some(writer), n.live.lock())
        } else {
            let live = n.live.lock();
            if self.cache.time_in_flight(&n.path) {
                (None, live)
            } else {
                drop(live);
                (Some(n.writer.lock()), n.live.lock())
            }
        };
        if let Some(live) = guard.as_ref() {
            if live.failed {
                bail!(error(libc::EIO));
            }
            if live.dirty
                && let Contents::Complete(file) = &live.contents
            {
                file.set_modified(time)?;
                return Ok(None);
            }
        }
        // GIO can set the time by path after closing the destination. The
        // worker takes the same live lock before claiming the queued blob.
        if let Some(entry) = self.cache.queued(&n.path)? {
            let file = File::open(self.cache.blobs.join(entry.blob))?;
            file.set_modified(time)?;
            file.sync_all()?;
            return Ok(None);
        }
        // A closed file's queued timestamp is conditional on the version
        // we saw. The worker verifies it before writing, so a stale positive
        // lookup need not wait for a refresh or target a newer replacement.
        let mut observed = None;
        let version = match guard.as_ref().map(|l| &l.contents) {
            Some(Contents::Ranged(item, _)) => item.version.clone(),
            Some(Contents::Complete(_)) => Some(self.cache.cached_version(&n.path)?),
            None => {
                let browse = self.uploads.is_some() && self.refresh.is_some();
                let mut item = self.item(n, browse)?;
                if browse
                    && item
                        .as_ref()
                        .is_none_or(|i| i.folder || i.version.is_none())
                {
                    item = self.lookup_item(n)?;
                }
                observed = item.filter(|i| !i.folder);
                observed.as_ref().and_then(|i| i.version.clone())
            }
        }
        .ok_or_else(|| error(libc::EOPNOTSUPP))?;
        if let Some(uploads) = &self.uploads {
            if self.drive.offline() {
                self.cache.queue_time(&n.path, &version, time)?;
            } else {
                self.cache.buffer_time(&n.path, &version, time)?;
            }
            uploads.save(&n.path, None, false);
            return Ok(observed.map(|mut item| {
                item.modified = time;
                self.item_attr(n.ino, item)
            }));
        }
        self.cache.require_clean(&n.path)?;
        let parent = self.parent(n);
        let result = self
            .drive
            .set_modified(self.cache.relative(&n.path)?, &version, time);
        let mut listing = parent.listing.lock();
        parent.invalidations.fetch_add(1, Ordering::Relaxed);
        *listing = None;
        let saved = result?;
        self.cache
            .commit_modified(&n.path, &version, &saved, None)?;
        if let Some(Contents::Ranged(item, _)) = guard.as_mut().map(|l| &mut l.contents) {
            *item = saved;
        }
        Ok(None)
    }

    fn write_at(&self, n: &Node, offset: u64, data: &[u8]) -> Result<()> {
        let _writer = n.edit();
        let mut guard = n.live.lock();
        let live = guard.as_mut().ok_or_else(|| error(libc::EBADF))?;
        self.modify(
            n,
            live,
            false,
            Some(Cache::write_span(offset, data.len())),
            |f| f.write_all_at(data, offset),
        )?;
        live.rewritten = if offset == 0 || live.rewritten == Some(offset) {
            offset.checked_add(data.len() as u64)
        } else {
            None
        };
        Ok(())
    }

    fn resize(
        &self,
        n: &Node,
        fh: Option<FileHandle>,
        size: u64,
        caller: Option<(INodeNo, u32)>,
    ) -> Result<()> {
        if fh.is_none() {
            let flags = libc::O_WRONLY | if size == 0 { libc::O_TRUNC } else { 0 };
            self.begin_for(n, OpenFlags(flags), false, caller)?;
            if size == 0 {
                return self.finish(n, WRITER, true);
            }
        } else if fh != Some(WRITER) {
            bail!(error(libc::EBADF));
        }
        let result = (|| {
            let mut writer = n.edit();
            let mut guard = n.live.lock();
            let live = guard.as_mut().ok_or_else(|| error(libc::EBADF))?;
            let rewritten = live.rewritten.take();
            self.modify(n, live, size == 0, Some(4096), |f| f.set_len(size))?;
            if fh == Some(WRITER)
                && !live.native
                && !n.unlinked
                && rewritten == Some(size)
                && let Some(main_part) = onlyoffice::main_part(&n.path)
                && self
                    .uploads
                    .as_ref()
                    .is_some_and(|u| u.office_open(&n.path))
                && let Contents::Complete(file) = &live.contents
                && onlyoffice::complete(file, size, main_part).is_ok()
            {
                self.commit_edit(n, &mut guard, writer.transfer.as_deref_mut())?;
            }
            Ok(())
        })();
        if fh.is_none() {
            return result.and(self.finish(n, WRITER, true));
        }
        result
    }
}

fn errno(err: anyhow::Error) -> Errno {
    if let Some(code) = err
        .downcast_ref::<io::Error>()
        .and_then(io::Error::raw_os_error)
    {
        if code != libc::ENOENT {
            event!("filesystem error errno={code}");
        }
        return io::Error::from_raw_os_error(code).into();
    }
    event!("filesystem error errno={}", libc::EIO);
    eprintln!("Filesystem error: {err:#}");
    Errno::EIO
}

impl Mount {
    fn save_errno(&self, err: anyhow::Error) -> Errno {
        self.cache.record_save_error(&err);
        errno(err)
    }
    fn empty(&self, reply: ReplyEmpty, result: Result<()>) {
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(self.save_errno(e)),
        }
    }
}

impl Filesystem for Mount {
    fn interrupt(&self, _: &Request, id: RequestId) -> Result<(), Errno> {
        self.reads.interrupt(id);
        if let Some(reads) = &self.shared_reads {
            reads.interrupt(id);
        }
        Ok(())
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        let _request = self.request_activity("statfs");
        let result = (|| -> Result<_> {
            let local = crate::drive::space(&self.cache.blobs)?;
            let (total, remaining) = if self.reconnecting() {
                local
            } else {
                self.drive.quota()?.unwrap_or(local)
            };
            Ok((total, remaining.min(total), self.cache.writable_bytes()?))
        })();
        match result {
            Ok((total, free, local)) => reply.statfs(
                total / 4096,
                free / 4096,
                free.min(local) / 4096,
                0,
                0,
                4096,
                255,
                4096,
            ),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _request = self.request_activity("rmdir");
        if let Some(shared) = &self.shared
            && shared::virtual_ino(parent)
        {
            return self.empty(reply, shared.remove(self, parent, name, true));
        }
        // An unvisited folder needs one listing so recursive callers know
        // whether to descend. Fetch without holding the namespace lock.
        if self.uploads.is_some() {
            let prepare = (|| -> Result<()> {
                let names = measure("namespace_read", || self.namespace.read());
                let n = self.child(parent, name)?;
                self.ordinary_write(&n, true)?;
                if self.local.path(&n.path)?.is_none()
                    && !self.cache.pending_folder(&n.path)?
                    && n.listing.lock().is_none()
                    && self.cache.browse_snapshot(&n.path)?.is_none()
                {
                    let generation = n.invalidations.load(Ordering::Relaxed);
                    drop(names);
                    actions::Actions::new(self).fetch(
                        &n.path,
                        Instant::now(),
                        &false.into(),
                        actions::Fetch::Rmdir(&n, generation),
                    )?;
                }
                Ok(())
            })();
            if prepare.is_err() {
                return self.empty(reply, prepare);
            }
        }
        let _guard = measure("namespace_write", || self.namespace.write());
        let result = (|| -> Result<()> {
            self.writable()?;
            let n = self.child(parent, name)?;
            self.ordinary_write(&n, true)?;
            if let Some(path) = self.local.path(&n.path)? {
                self.local.rmdir(&self.cache, &n.path, &path)?;
                self.lock_index().relocate(&n.path, None);
                return Ok(());
            }
            if self.local.contains_root(&n.path) {
                bail!(error(libc::ENOTEMPTY));
            }
            if self.uploads.is_some() && self.cache.cancel_folder(&n.path)? {
                *self.parent(&n).listing.lock() = None;
                self.lock_index().relocate(&n.path, None);
                return Ok(());
            }
            if let Some(uploads) = &self.uploads {
                let item = self.delete_target(&n)?;
                if !item.folder {
                    bail!(error(libc::ENOTDIR));
                }
                let mut children = match n.listing.lock().as_ref() {
                    Some((_, listing)) => listing.clone(),
                    None => {
                        let snapshot = self
                            .cache
                            .browse_snapshot(&n.path)?
                            .ok_or_else(|| error(libc::ESTALE))?;
                        if snapshot.links.is_some_and(|links| !links.is_empty()) {
                            bail!(error(libc::ENOTEMPTY));
                        }
                        snapshot.items
                    }
                };
                self.cache.overlay(&n.path, &mut children)?;
                if !children.is_empty() {
                    bail!(error(libc::ENOTEMPTY));
                }
                if self.lock_index().open_descendant(&n.path).is_some() {
                    bail!(error(libc::EBUSY));
                }
                self.cache.require_no_edits(&n.path)?;
                return self.queue_delete(uploads, &n, &item);
            }
            if self.drive.offline() || self.drive.disconnected() {
                bail!(error(libc::ENETDOWN));
            }
            if self.lock_index().open_descendant(&n.path).is_some() {
                bail!(error(libc::EBUSY));
            }
            self.cache.require_clean(&n.path)?;
            let item = self.lookup_item(&n)?.ok_or_else(|| error(libc::ENOENT))?;
            if !item.folder {
                bail!(error(libc::ENOTDIR));
            }
            let version = item.version.context("Missing directory version")?;
            self.cache.invalidate(&n.path)?;
            let removed = self
                .drive
                .remove_dir(self.cache.relative(&n.path)?, &version);
            *self.parent(&n).listing.lock() = None;
            *n.listing.lock() = None;
            removed?;
            self.cache
                .completed(&self.cache.db.lock(), "delete_folder", &n.path, None);
            self.lock_index().relocate(&n.path, None);
            event!("empty directory removed");
            Ok(())
        })();
        self.empty(reply, result);
    }

    fn destroy(&self) {
        if self.cache.flush_buffered_times().is_err() {
            event!("timestamp batch failed during shutdown");
        }
        if let Some(refresh) = &self.refresh {
            refresh.stop();
        }
        if let Some(tx) = &self.shutdown {
            let _ = tx.send(crate::shutdown::Event::Disconnected);
        }
    }

    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        if let (Some(provider), Some(uploads)) = (&self.thumbnails, &self.uploads) {
            provider.watch_reconnect(uploads);
        }
        let _ = config.add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC);
        self.start_reads()?;
        if let Some(shared) = &self.shared
            && self.refresh.is_some()
        {
            self.shared_refresh = Some(shared::browse::Refresh::start(shared.clone(), self)?);
        }
        if let Some(uploads) = &self.uploads
            && !self.drive.offline()
        {
            for (path, state) in self.cache.pending_folders().map_err(io::Error::other)? {
                if state != "conflict" {
                    uploads.schedule(&path);
                }
            }
            for job in self.cache.pending_moves().map_err(io::Error::other)? {
                if job.state == "queued" {
                    uploads.schedule_move(&job.path);
                }
            }
            for job in self.cache.pending_deletes().map_err(io::Error::other)? {
                if self
                    .cache
                    .delete_ready(&job.path)
                    .map_err(io::Error::other)?
                {
                    uploads.schedule(&job.path);
                }
            }
            for (path, state) in self.cache.pending_times().map_err(io::Error::other)? {
                if state == "queued" {
                    uploads.save(&path, None, false);
                }
            }
            self.schedule_saved_files(uploads)
                .map_err(io::Error::other)?;
        }
        if let Some(refresh) = &self.refresh {
            refresh.queue.warm(self);
        }
        Ok(())
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        let _request = self.request_activity("readlink");
        match self
            .shared
            .as_ref()
            .ok_or_else(|| error(libc::EINVAL))
            .and_then(|s| s.readlink(ino))
        {
            Ok(text) => reply.data(text.as_bytes()),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let _request = self.request_activity("lookup");
        let result = (|| {
            if let Some(shared) = &self.shared
                && shared::virtual_ino(parent)
            {
                return shared.lookup(
                    self,
                    parent,
                    name.to_str().ok_or_else(|| error(libc::EINVAL))?,
                );
            }
            let _guard = measure("namespace_read", || self.namespace.read());
            let n = self.child(parent, name)?;
            if let Some(shared) = &self.shared {
                shared.guard_real(self.cache.relative(&n.path)?)?;
            }
            if let Some(attr) = self.visible_attr(&n, true)? {
                return Ok(attr);
            }
            if self.trash_probe(&n) {
                return Ok(self.marker_attr(TRASH_MARKER));
            }
            if let Some(shared) = &self.shared
                && let Some(&(ino, _)) = shared
                    .extra(self, &self.parent(&n), Some(split(&n.path).1))?
                    .values()
                    .next()
            {
                return shared.attr(self, ino);
            }
            if self.tracker_name(&n)? {
                return Ok(self.marker_attr(TRACKER_MARKER));
            }
            Err(error(libc::ENOENT))
        })();
        match result {
            Ok(attr)
                if matches!(attr.ino, TRASH_MARKER | TRACKER_MARKER)
                    || shared::virtual_ino(attr.ino) =>
            {
                reply.entry(&Duration::ZERO, &attr, Generation(0))
            }
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let _request = self.request_activity("getattr");
        if (ino == TRASH_MARKER && self.trash_probe.is_some())
            || (ino == TRACKER_MARKER && self.tracker_ignore)
        {
            return reply.attr(&Duration::ZERO, &self.marker_attr(ino));
        }
        if let Some(shared) = &self.shared
            && shared::virtual_ino(ino)
        {
            return match shared.attr(self, ino) {
                Ok(attr) => reply.attr(&Duration::ZERO, &attr),
                Err(e) => reply.error(errno(e)),
            };
        }
        let _guard = measure("namespace_read", || self.namespace.read());
        match self.node(ino).and_then(|n| {
            self.visible_attr(&n, true)?
                .ok_or_else(|| error(libc::ENOENT))
        }) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        changes: SetAttr,
        fh: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        let _request = self.request_activity("setattr");
        if let Some(shared) = &self.shared
            && shared::virtual_ino(ino)
        {
            return match shared.setattr(self, ino, changes, fh, req.pid()) {
                Ok(attr) => reply.attr(&Duration::ZERO, &attr),
                Err(e) => reply.error(self.save_errno(e)),
            };
        }
        let result = (|| {
            let (_guard, n) = self.access_node(true, || self.node(ino))?;
            self.ordinary_write(&n, false)?;
            if changes.mode.is_some() || changes.uid.is_some() || changes.gid.is_some() {
                // Editors commonly restore the original mode and owner on
                // their temporary file. Accept only exact no-op requests.
                let current = self.attr(&n)?;
                if changes.mode.is_some_and(|m| m.bits() != current.perm)
                    || changes.uid.is_some_and(|uid| uid != current.uid)
                    || changes.gid.is_some_and(|gid| gid != current.gid)
                {
                    bail!(error(libc::EOPNOTSUPP));
                }
            }
            // Copy tools commonly pass atime and mtime together. The mount
            // mirrors mtime for atime and cannot store a distinct access time.
            let modified = match changes.mtime {
                Some(TimeOrNow::SpecificTime(t)) => Some(t),
                Some(TimeOrNow::Now) if changes.size.is_none() => Some(SystemTime::now()),
                _ => None,
            };
            if changes.atime.is_some() && changes.size.is_none() && modified.is_none() {
                bail!(error(libc::EOPNOTSUPP));
            }
            if let Some(size) = changes.size {
                self.resize(&n, fh, size, Some((ino, req.pid())))?;
            }
            if let Some(t) = modified
                && let Some(attr) = self.set_modified(&n, t)?
            {
                return Ok(attr);
            }
            self.attr(&n)
        })();
        match result {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(self.save_errno(e)),
        }
    }

    fn opendir(&self, _: &Request, _: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        let fh = FileHandle(self.next_directory.fetch_add(1, Ordering::Relaxed));
        reply.opened(fh, FopenFlags::empty());
    }

    fn releasedir(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        self.directories.lock().remove(&fh);
        reply.ok();
    }

    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let _request = self.request_activity("readdir");
        // A refresh or rename between FUSE pages must not shift the
        // offsets in an already open enumeration. Rewinding reads anew.
        let page = if offset == 0 {
            self.directories.lock().remove(&fh);
            None
        } else {
            self.directories.lock().get(&fh).cloned()
        };
        let result = (|| -> Result<()> {
            let stream = if let Some(shared) = &self.shared
                && shared::virtual_ino(ino)
            {
                let first = page.is_none();
                let page = shared.page(self, ino, page)?;
                if first && !self.ttl.is_zero() {
                    self.directories.lock().insert(fh, page.clone());
                }
                page
            } else if let Some(page) = page {
                page
            } else {
                let _guard = measure("namespace_read", || self.namespace.read());
                let n = self.node(ino)?;
                // Keep the listing locked through the overlay. A worker may
                // otherwise move a name from the journal to the listing in
                // between and leave it out of this directory read.
                let (items, extra) = self.with_listing(&n, true, |listing| -> Result<_> {
                    let mut items = listing.clone();
                    if self.local.path(&n.path)?.is_none() {
                        self.cache.overlay(&n.path, &mut items)?;
                        self.local.merge(&n.path, &mut items)?;
                    }
                    let extra = self
                        .shared
                        .as_ref()
                        .map(|s| s.extra(self, &n, None))
                        .transpose()?
                        .unwrap_or_default();
                    Ok((items, extra))
                })??;
                let mut ahead = Vec::new();
                let mut entries = Vec::with_capacity(items.len() + extra.len() + 2);
                entries.push((".".into(), ino, FileType::Directory));
                entries.push(("..".into(), self.parent(&n).ino, FileType::Directory));
                for (name, item) in &items {
                    let kind = if item.folder {
                        FileType::Directory
                    } else {
                        FileType::RegularFile
                    };
                    let child = self.child(ino, OsStr::new(name))?;
                    if item.folder && self.refresh.is_some() && ahead.len() < browse::CAPACITY {
                        ahead.push(child.clone());
                    }
                    entries.push((name.clone(), child.ino, kind));
                }
                if let Some(refresh) = &self.refresh {
                    refresh.queue.ahead(ahead, n.path == self.cache.root());
                }
                for (name, (child, kind)) in extra {
                    if !items.contains_key(&name) {
                        entries.push((name, child, kind));
                    }
                }
                let page = Arc::new(DirectoryPage {
                    entries,
                    owner_revision: None,
                });
                self.directories.lock().insert(fh, page.clone());
                page
            };
            for (i, (name, child, kind)) in stream.entries.iter().enumerate().skip(offset as usize)
            {
                if reply.add(*child, i as u64 + 1, *kind, name) {
                    break;
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let _request = self.request_activity("open");
        match self.open_existing(ino, flags, req.pid()) {
            Ok(fh) => reply.opened(fh, DIRECT),
            Err(e) => reply.error(self.save_errno(e)),
        }
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        flags: OpenFlags,
        _: bool,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let _request = self.request_activity("create");
        if let Some(shared) = &self.shared
            && shared::virtual_ino(parent)
        {
            return match shared.create(self, parent, name) {
                Ok((attr, fh)) => reply.created(&Duration::ZERO, &attr, Generation(0), fh, DIRECT),
                Err(e) => reply.error(self.save_errno(e)),
            };
        }
        match self.create_file(parent, name, flags) {
            Ok((attr, fh)) => reply.created(&TTL, &attr, Generation(0), fh, DIRECT),
            Err(e) => reply.error(self.save_errno(e)),
        }
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let _request = self.request_activity("mkdir");
        if let Some(shared) = &self.shared
            && shared::virtual_ino(parent)
        {
            return match shared.mkdir(self, parent, name) {
                Ok(attr) => reply.entry(&Duration::ZERO, &attr, Generation(0)),
                Err(e) => reply.error(errno(e)),
            };
        }
        let _guard = measure("namespace_read", || self.namespace.read());
        let result = self.child(parent, name).and_then(|n| {
            self.ordinary_write(&n, false)?;
            if self.trash_probe(&n) {
                bail!(error(libc::EEXIST));
            }
            // Serialize creation of this name with file opens. A slow read
            // elsewhere in the drive must not hold up an entire tree copy.
            let live = n.live.lock();
            if self.cache.move_view(&n.path)?.is_some() {
                bail!(error(libc::EBUSY));
            }
            if live.is_some() {
                bail!(error(libc::EEXIST));
            }
            if let Some(uploads) = &self.uploads
                && self.local.path(&n.path)?.is_none()
                && !self.local.rules.matches(self.cache.relative(&n.path)?)
            {
                // Queued mkdir can merge a collision by path. Don't allow
                // a new tree under an unverified ancestor during an outage.
                if uploads.reconnecting() {
                    bail!(error(libc::ENETDOWN));
                }
                // Linux normally issued LOOKUP already. Use only known
                // children here: don't refresh a directory to confirm a miss.
                let parent = self.parent(&n);
                if !self.cache.pending_folder(&parent.path)?
                    && let Some(listing) = parent.listing.try_lock()
                    && listing
                        .as_ref()
                        .is_some_and(|(_, entries)| entries.contains_key(split(&n.path).1))
                {
                    bail!(error(libc::EEXIST));
                }
                let mut listing = n.listing.lock();
                let item = self.cache.queue_folder(&n.path)?;
                *listing = None;
                uploads.schedule(&n.path);
                return Ok(self.item_attr(n.ino, item));
            }
            if self.lookup_item(&n)?.is_some() {
                bail!(error(libc::EEXIST));
            }
            if let Some(path) = self.local.path(&n.path)? {
                std::fs::create_dir(path)?;
            } else if self.local.rules.matches(self.cache.relative(&n.path)?) {
                self.local.create(&self.cache, &n.path)?;
            } else if self.drive.offline() || self.drive.disconnected() {
                bail!(error(libc::ENETDOWN));
            } else {
                self.cache.require_parent(&n.path)?;
                self.cache.invalidate(&n.path)?;
                self.drive.mkdir(self.cache.relative(&n.path)?)?;
                self.cache
                    .completed(&self.cache.db.lock(), "folder", &n.path, None);
                *self.parent(&n).listing.lock() = None;
            }
            drop(live);
            self.attr(&n)
        });
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let _request = self.request_activity("rename");
        if let Some(name) = name.to_str() {
            crate::logging::foreground::names(name, newname.to_str());
        }
        if let Some(shared) = &self.shared
            && (shared::virtual_ino(parent) || shared::virtual_ino(newparent))
        {
            // EXDEV invites a recursive copy-and-delete fallback. A key
            // under the catalog is the owner's root, never a movable folder.
            if parent == shared::CATALOG || newparent == shared::CATALOG {
                return reply.error(Errno::EPERM);
            }
            if !shared::virtual_ino(parent) || !shared::virtual_ino(newparent) {
                let (ordinary, child) = if shared::virtual_ino(parent) {
                    (newparent, newname)
                } else {
                    (parent, name)
                };
                let _guard = measure("namespace_read", || self.namespace.read());
                if let Err(e) = self
                    .child(ordinary, child)
                    .and_then(|n| self.ordinary_write(&n, true))
                {
                    return reply.error(errno(e));
                }
                return reply.error(Errno::EXDEV);
            }
            return self.empty(
                reply,
                shared.rename(self, (parent, name), (newparent, newname), flags),
            );
        }
        self.empty(
            reply,
            self.change_name(Some((parent, name, flags)), newparent, newname),
        );
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _request = self.request_activity("unlink");
        if let Some(shared) = &self.shared
            && shared::virtual_ino(parent)
        {
            return self.empty(reply, shared.remove(self, parent, name, false));
        }
        self.empty(reply, self.change_name(None, parent, name));
    }

    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let _request = self.request_activity("read");
        if ino == TRACKER_MARKER && self.tracker_ignore {
            return reply.data(&[]);
        }
        if let Some(reads) = &self.shared_reads
            && shared::virtual_ino(ino)
        {
            if let Some(result) = self
                .shared
                .as_ref()
                .and_then(|s| s.read_edit(ino, fh, offset, size))
            {
                return match result {
                    Ok(buf) => reply.data(&buf),
                    Err(e) => reply.error(errno(e)),
                };
            }
            return reads.submit(req, ino, fh, offset, size, reply);
        }
        self.read_file(req, ino, fh, offset, size, reply);
    }

    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let _request = self.request_activity("write");
        if let Some(shared) = &self.shared
            && shared::virtual_ino(ino)
        {
            return match shared.write(self, ino, fh, offset, data) {
                Ok(()) => reply.written(data.len() as u32),
                Err(e) => reply.error(self.save_errno(e)),
            };
        }
        let _guard = measure("namespace_read", || self.namespace.read());
        let result = self.node(ino).and_then(|n| {
            if fh != WRITER {
                bail!(error(libc::EBADF));
            }
            self.write_at(&n, offset, data)
        });
        match result {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(self.save_errno(e)),
        }
    }

    fn flush(&self, _: &Request, ino: INodeNo, fh: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        let _request = self.request_activity("flush");
        if let Some(shared) = &self.shared
            && shared::virtual_ino(ino)
        {
            return self.empty(reply, shared.finish(self, ino, fh, false));
        }
        // exec closes inherited descriptors even when another thread is
        // reading them. Readers have nothing to commit; RELEASE owns refs.
        if fh != WRITER {
            return reply.ok();
        }
        let _guard = measure("namespace_read", || self.namespace.read());
        self.empty(
            reply,
            self.node(ino).and_then(|n| self.finish(&n, fh, false)),
        );
    }

    fn fsync(&self, _: &Request, ino: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        let _request = self.request_activity("fsync");
        if ino == TRACKER_MARKER && self.tracker_ignore {
            return reply.ok();
        }
        if let Some(shared) = &self.shared
            && shared::virtual_ino(ino)
        {
            return self.empty(reply, shared.finish(self, ino, fh, false));
        }
        let _guard = measure("namespace_read", || self.namespace.read());
        self.empty(
            reply,
            self.node(ino).and_then(|n| self.finish(&n, fh, false)),
        );
    }

    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        let _request = self.request_activity("release");
        if ino == TRACKER_MARKER && self.tracker_ignore {
            return reply.ok();
        }
        if let Some(shared) = &self.shared
            && shared::virtual_ino(ino)
        {
            if let Some(reads) = &self.shared_reads {
                reads.release(fh);
            }
            return self.empty(reply, shared.finish(self, ino, fh, true));
        }
        self.reads.release(ino, fh);
        let _guard = measure("namespace_read", || self.namespace.read());
        self.empty(
            reply,
            self.node(ino).and_then(|n| self.finish(&n, fh, true)),
        );
    }
}
