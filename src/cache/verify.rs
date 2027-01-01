//! Read the journal without mount recovery, eviction, or a long-lived WAL reader.
use super::Cache;
use crate::{
    drive::{Drive, FileHashes, Item, Version, valid_name},
    scope,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs::{self, File},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};

pub struct VerificationReport {
    pub text: String,
    pub attention: bool,
}

#[derive(Default)]
struct Progress {
    phase: AtomicUsize,
    folders: AtomicUsize,
    entries: AtomicUsize,
}

// The CLI's signal handler runs on a dedicated thread. Wait for a private
// WAL copy to be removed before exiting, including during a failed read.
static COPYING: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
static CANCELLED: AtomicBool = AtomicBool::new(false);

impl Progress {
    // Keep reporting while the caller is waiting for a page or hashing a
    // large file. Dropping the sender wakes the reporter immediately.
    fn watch(
        &self,
        stop: mpsc::Receiver<()>,
        interval: Duration,
        mut show: impl FnMut(&str, usize, usize),
    ) {
        while stop.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Timeout) {
            let phase = match self.phase.load(Relaxed) {
                0 => "Reading cache",
                1 => "Connecting",
                2 => "Verifying",
                _ => "Rechecking cache",
            };
            show(
                phase,
                self.folders.load(Relaxed),
                self.entries.load(Relaxed),
            );
        }
    }
}

#[derive(PartialEq)]
struct CopyInfo {
    blob: String,
    state: String,
    version: Option<Version>,
    size: i64,
}

#[derive(PartialEq)]
struct Snapshot {
    drive: String,
    identity: String,
    selected: String,
    files: BTreeMap<String, CopyInfo>,
    ranges: BTreeMap<String, Vec<Version>>,
    pins: BTreeMap<String, bool>,
    jobs: BTreeSet<(String, String)>,
    local: BTreeSet<String>,
}

fn under(path: &str, parent: &str) -> bool {
    parent == "/"
        || path == parent
        || path
            .strip_prefix(parent)
            .is_some_and(|s| s.starts_with('/'))
}

fn excluded(path: &str, roots: &BTreeSet<String>) -> bool {
    roots.contains(path)
        || path
            .match_indices('/')
            .skip(1)
            .any(|(i, _)| roots.contains(&path[..i]))
}

impl Snapshot {
    fn load(root: &Path, path: &str) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let index = root.join("index.sqlite");
        let wal = root.join("index.sqlite-wal");
        // Serialize the live/stopped decision and read with Cache startup
        // and shutdown. No lock is held during Graph requests or hashing.
        let lifecycle = File::open(root)?;
        lifecycle
            .try_lock_shared()
            .context("Cache is starting or stopping. Retry verification.")?;
        let lock = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join("lock"))?;
        ensure!(lock.metadata()?.is_file(), "Invalid cache lock");
        match lock.try_lock_shared() {
            Err(std::fs::TryLockError::WouldBlock) => {
                // A live mount owns the WAL. Never use immutable mode here.
                ensure!(
                    wal.try_exists()? && root.join("index.sqlite-shm").try_exists()?,
                    "Cache is starting or stopping. Retry verification."
                );
                Self::read(&mut Connection::open_with_flags(index, flags)?, path)
            }
            Err(e) => Err(e.into()),
            Ok(()) => {
                // A normal read-only connection can create WAL sidecars even
                // after a clean shutdown. Immutable reads ignore outstanding WAL
                // records, so only use them when there are none.
                if !wal.try_exists()? {
                    let mut uri = url::Url::from_file_path(index.canonicalize()?)
                        .map_err(|_| anyhow::anyhow!("Invalid index path"))?;
                    ensure!(index.symlink_metadata()?.is_file(), "Invalid cache index");
                    uri.set_query(Some("immutable=1"));
                    return Self::read(
                        &mut Connection::open_with_flags(
                            uri.as_str(),
                            flags | OpenFlags::SQLITE_OPEN_URI,
                        )?,
                        path,
                    );
                }
                // Recover the WAL index only in a disposable private copy.
                let _guard = COPYING.lock();
                ensure!(!CANCELLED.load(Relaxed), "Verification cancelled");
                let tmp = tempfile::Builder::new()
                    .permissions(fs::Permissions::from_mode(0o700))
                    // TMPDIR can point inside a cloud-synced folder.
                    .tempdir_in("/var/tmp")?;
                for name in ["index.sqlite", "index.sqlite-wal"] {
                    let mut src = File::options()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                        .open(root.join(name))?;
                    ensure!(src.metadata()?.is_file(), "Invalid cache index");
                    use std::io::{Read, Write};
                    let mut dest = File::create_new(tmp.path().join(name))?;
                    let mut buf = vec![0; 256 * 1024];
                    loop {
                        ensure!(!CANCELLED.load(Relaxed), "Verification cancelled");
                        let n = src.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        dest.write_all(&buf[..n])?;
                    }
                }
                let snapshot = Self::read(
                    &mut Connection::open_with_flags(tmp.path().join("index.sqlite"), flags)?,
                    path,
                );
                tmp.close()
                    .context("Could not remove temporary verification index")?;
                snapshot
            }
        }
    }

    fn read(db: &mut Connection, path: &str) -> Result<Self> {
        // Interrupt long sorts as well as scans while the signal handler
        // waits for the private WAL copy to be cleaned up.
        db.progress_handler(1000, Some(|| CANCELLED.load(Relaxed)))?;
        // SQLite sort spills otherwise follow SQLITE_TMPDIR or TMPDIR,
        // which may be on a synced volume.
        db.pragma_update(None, "temp_store", "MEMORY")?;
        let tx = db.transaction()?;
        let (identity, selected) = scope::last_scope(&tx)?.context("Mount this profile first")?;
        let target = scope::absolute(&selected, path)?;
        let base = target.trim_end_matches('/');
        let bounds = params![target, format!("{base}/"), format!("{base}0")];
        let mut snapshot = Self {
            drive: scope::stored_drive(&tx)?.context("Unknown cache drive")?,
            identity,
            selected,
            files: BTreeMap::new(),
            ranges: BTreeMap::new(),
            pins: BTreeMap::new(),
            jobs: BTreeSet::new(),
            local: BTreeSet::new(),
        };
        let relative = |key: String| -> Result<String> {
            ensure!(!CANCELLED.load(Relaxed), "Verification cancelled");
            Ok(scope::relative(&snapshot.selected, &key)?.to_owned())
        };
        let mut dirs = tx.prepare("SELECT path FROM local_dirs")?;
        for key in dirs.query_map([], |r| r.get::<_, String>(0))? {
            let key = key?;
            ensure!(!under(&target, &key), "Cannot verify local-only contents");
            if under(&key, &target) {
                snapshot.local.insert(relative(key)?);
            }
        }
        // An ordinary local edit can mask an online ancestor folder.
        let mut ancestor = tx.prepare("SELECT state FROM files WHERE path=? AND state!='clean'")?;
        for (i, _) in path.match_indices('/').skip(1) {
            let parent = &path[..i];
            let key = scope::absolute(&snapshot.selected, parent)?;
            if let Some(row) = ancestor.query([key])?.next()? {
                let state: String = row.get(0)?;
                snapshot
                    .jobs
                    .insert((parent.to_owned(), format!("ancestor file ({state})")));
            }
        }
        let mut files =
            tx.prepare("SELECT * FROM files WHERE path=?1 OR (path>=?2 AND path<?3)")?;
        let mut rows = files.query(bounds)?;
        while let Some(row) = rows.next()? {
            let entry = super::Entry::row(row)?;
            ensure!(valid_name(&entry.blob), "Invalid cache entry");
            snapshot.files.insert(
                relative(entry.path)?,
                CopyInfo {
                    blob: entry.blob,
                    state: entry.state,
                    version: entry.version,
                    size: row.get("size")?,
                },
            );
        }
        let mut ranges = tx.prepare(
            "SELECT DISTINCT path,id,etag FROM ranges WHERE path=?1 OR (path>=?2 AND path<?3)
             ORDER BY path,id,etag",
        )?;
        let mut rows = ranges.query(bounds)?;
        while let Some(row) = rows.next()? {
            snapshot
                .ranges
                .entry(relative(row.get(0)?)?)
                .or_default()
                .push(Version {
                    id: row.get(1)?,
                    etag: row.get(2)?,
                });
        }
        let mut pins = tx.prepare("SELECT path,complete=1 FROM pins")?;
        let mut rows = pins.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            if under(&target, &key) || under(&key, &target) {
                snapshot.pins.insert(key, row.get(1)?);
            }
        }
        for (key, state) in super::timestamps::pending(&tx)? {
            if under(&key, &target) || under(&target, &key) {
                snapshot
                    .jobs
                    .insert((relative(key)?, format!("timestamp-{state}")));
            }
        }
        let mut jobs = tx.prepare(
            "SELECT path,'folder-'||state FROM pending_dirs
             UNION ALL SELECT path,'move-'||state FROM pending_moves
             UNION ALL SELECT source,'move-source-'||state FROM pending_moves
             UNION ALL SELECT path,'delete-'||state FROM pending_deletes",
        )?;
        let mut rows = jobs.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            if under(&key, &target) || under(&target, &key) {
                snapshot.jobs.insert((relative(key)?, row.get(1)?));
            }
        }
        // Cancelled deletes are historical notices in status and Activity.
        // Only pending_deletes represents outstanding work.
        Ok(snapshot)
    }

    fn pinned(&self, absolute: &str) -> bool {
        self.pins.contains_key("/")
            || self.pins.contains_key(absolute)
            || absolute
                .match_indices('/')
                .skip(1)
                .any(|(i, _)| self.pins.contains_key(&absolute[..i]))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Content,
    Metadata,
    Online,
    Partial,
    Pending,
    Conflict,
    Changed,
    Missing,
    Unavailable,
    Mismatch,
    Incomplete,
    Skipped,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Content => "Content verified",
            Self::Metadata => "Metadata only",
            Self::Online => "Online only",
            Self::Partial => "Ranges only",
            Self::Pending => "Pending edits",
            Self::Conflict => "Conflicts",
            Self::Changed => "Version changed",
            Self::Missing => "Not listed online",
            Self::Unavailable => "Copy unavailable",
            Self::Mismatch => "Size/checksum mismatch",
            Self::Incomplete => "Missing pinned copy",
            Self::Skipped => "Shortcuts skipped",
        }
    }

    fn needs_attention(self) -> bool {
        !matches!(
            self,
            Self::Content | Self::Metadata | Self::Online | Self::Partial | Self::Skipped
        )
    }
}

fn blob(root: &Path, info: &CopyInfo) -> std::io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("files").join(&info.blob))
}

fn inspect(
    root: &Path,
    info: &CopyInfo,
    remote: Option<&Item>,
    hashes: Option<&FileHashes>,
    detail: Option<&mut String>,
) -> Status {
    let Ok(mut file) = blob(root, info) else {
        return Status::Unavailable;
    };
    let Ok(before) = file.metadata() else {
        return Status::Unavailable;
    };
    if !before.is_file() {
        return Status::Unavailable;
    }
    if info.state != "clean" {
        return if info.state == "conflict" {
            Status::Conflict
        } else {
            Status::Pending
        };
    }
    let Some(item) = remote else {
        return Status::Missing;
    };
    let Some(remote) = item
        .version
        .as_ref()
        .filter(|v| !item.folder && !v.id.is_empty() && !matches!(v.etag.trim(), "" | "*"))
    else {
        return Status::Changed;
    };
    if info.version.as_ref() == Some(remote) {
        return compare_contents(root, info, item, hashes, &mut file, &before);
    }
    // A checksum match helps diagnose a stale badge but cannot authorize
    // a new version for subsequent writes. Keep the attention status.
    if let (Some(local), Some(detail)) = (&info.version, detail) {
        if local.id != remote.id {
            detail.push_str(" (different item ID)");
        } else {
            detail.push_str(
                match compare_contents(root, info, item, hashes, &mut file, &before) {
                    Status::Content => " (same item, eTag changed, checksums match)",
                    Status::Metadata => {
                        " (same item, eTag changed, size matches, no supported checksum)"
                    }
                    Status::Mismatch => " (same item, eTag changed, size or checksum mismatch)",
                    _ => " (same item, eTag changed, comparison unavailable)",
                },
            );
        }
    }
    Status::Changed
}

fn compare_contents(
    root: &Path,
    info: &CopyInfo,
    item: &Item,
    hashes: Option<&FileHashes>,
    file: &mut File,
    before: &fs::Metadata,
) -> Status {
    if before.len() != item.size || u64::try_from(info.size).ok() != Some(item.size) {
        return Status::Mismatch;
    }
    let Some(hashes) = hashes else {
        return Status::Metadata;
    };
    let result = hashes.verify(file, item.size);
    let stamp = |m: &fs::Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec(), m.len());
    if !fs::symlink_metadata(root.join("files").join(&info.blob))
        .is_ok_and(|after| stamp(&after) == stamp(before))
    {
        return Status::Unavailable;
    }
    match result {
        Ok(true) => Status::Content,
        Ok(false) => Status::Metadata,
        Err(e) if e.is::<std::io::Error>() => Status::Unavailable,
        Err(_) => Status::Mismatch,
    }
}

#[derive(Default)]
struct Report {
    counts: BTreeMap<Status, usize>,
    lines: String,
    attention: bool,
    details: bool,
}

impl Report {
    fn record(&mut self, path: &str, status: Status, detail: &str) -> Result<()> {
        *self.counts.entry(status).or_default() += 1;
        self.attention |= status.needs_attention();
        if self.details || status.needs_attention() || status == Status::Skipped {
            writeln!(self.lines, "{}\t{path:?}{detail}", status.label())?;
        }
        Ok(())
    }

    fn finish(self, path: &str) -> Result<VerificationReport> {
        let mut text = format!("Verification: {path:?}\n");
        let files: usize = self
            .counts
            .iter()
            .filter(|(status, _)| **status != Status::Skipped)
            .map(|(_, n)| n)
            .sum();
        writeln!(text, "{:<26} {files}", "File paths inspected")?;
        for (status, count) in &self.counts {
            writeln!(text, "{:<26} {count}", status.label())?;
        }
        text.push_str(&self.lines);
        if self.counts.contains_key(&Status::Metadata) {
            text.push_str(
                "Metadata only: ID, version and size match; no supported checksum available.\n",
            );
        }
        if self.counts.contains_key(&Status::Conflict) {
            text.push_str(
                "Review conflicts in Sync status. Keep both if you need both versions.\n",
            );
        }
        if self.counts.contains_key(&Status::Pending) {
            text.push_str("Close editors and check status. Compare pending saves online before retrying sync.\n");
        }
        if self.counts.contains_key(&Status::Incomplete) {
            text.push_str("Check the sync queue and retry Always keep on this device.\n");
        }
        if self.counts.contains_key(&Status::Mismatch)
            || self.counts.contains_key(&Status::Unavailable)
        {
            text.push_str("Do not rely on the affected cached copies. Check disk health and obtain a separate online copy before recovery.\n");
        }
        if self.attention {
            text.push_str("Keep the cache. Compare online copies and protect unsynced edits before replacing anything. See docs/recovery.md.\n");
        }
        text.push_str(
            "Verification left cached content, journal records and saved credentials unchanged.\n",
        );
        Ok(VerificationReport {
            text,
            attention: self.attention,
        })
    }
}

impl Cache {
    /// Install only in the standalone verify command, never in a mount.
    pub fn verification_signals() -> Result<()> {
        ctrlc::set_handler(|| {
            CANCELLED.store(true, Relaxed);
            let _guard = COPYING.lock();
            std::process::exit(130);
        })?;
        Ok(())
    }

    pub fn verify(
        root: &Path,
        path: &str,
        details: bool,
        connect: impl FnOnce(&str) -> Result<Box<dyn Drive>>,
    ) -> Result<VerificationReport> {
        let meta = root.metadata()?;
        ensure!(
            meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o077 == 0,
            "State directory must be private (mode 0700)"
        );
        let progress = Progress::default();
        std::thread::scope(|scope| {
            let (_guard, stop) = mpsc::channel();
            let progress = &progress;
            scope.spawn(move || {
                let mut announced_connection = false;
                progress.watch(stop, Duration::from_secs(3), |phase, folders, entries| {
                    if phase == "Connecting" {
                        // Keep the device code visible while waiting for sign-in.
                        if !announced_connection {
                            eprintln!("Connecting…");
                            announced_connection = true;
                        }
                    } else {
                        eprintln!("{phase}: {folders} folders listed, {entries} entries checked");
                    }
                })
            });
            let snapshot = Snapshot::load(root, path)?;
            ensure!(
                root.join("files").symlink_metadata()?.is_dir(),
                "Invalid cache directory"
            );
            progress.phase.store(1, Relaxed);
            let drive = connect(&snapshot.drive)?;
            ensure!(
                snapshot.drive == drive.drive_identity() && snapshot.identity == drive.identity(),
                "Use the same account, drive and folder as the last mount"
            );
            let current = if snapshot.identity == snapshot.drive {
                "/".to_owned()
            } else {
                let chain = drive.folder_chain(&snapshot.identity)?;
                ensure!(!chain.is_empty(), "Selected folder could not be resolved");
                scope::folder_path(&chain)?
            };
            ensure!(
                snapshot.selected == current,
                "Selected folder moved or renamed. Check status and the previous mount before retrying."
            );
            progress.phase.store(2, Relaxed);
            snapshot.scan(root, path, details, &*drive, progress)
        })
    }
}

impl Snapshot {
    fn scan(
        &self,
        root: &Path,
        path: &str,
        details: bool,
        drive: &dyn Drive,
        progress: &Progress,
    ) -> Result<VerificationReport> {
        let snapshot = self;
        let mut report = Report {
            details,
            ..Default::default()
        };
        let mut seen = BTreeSet::new();
        for key in &snapshot.local {
            writeln!(report.lines, "Local-only folder skipped\t{key:?}")?;
        }
        let mut found = path == "/";
        let mut listed_pins = BTreeSet::new();
        let mut dirs = vec!["/".to_owned()];
        // Walk ancestors too: a selected path must never traverse a shortcut.
        while let Some(dir) = dirs.pop() {
            let listing = drive.verification_listing(&dir).map_err(|err| {
                if let Some(crate::drive::RetryAfter(delay)) = err.downcast_ref() {
                    anyhow::anyhow!("Incomplete verification at {dir:?}: server busy. Retry in {} seconds.", delay.as_secs())
                } else {
                    err.context(format!("Incomplete verification: could not list online folder {dir:?}. Check connectivity and access, then retry."))
                }
            })?;
            progress.folders.fetch_add(1, Relaxed);
            let child = |name: &str| format!("{}/{name}", dir.trim_end_matches('/'));
            for name in listing.shortcuts.keys() {
                let key = child(name);
                ensure!(
                    !listing.items.contains_key(name),
                    "Incomplete verification: inconsistent folder listing. Retry."
                );
                if snapshot.local.contains(&key) {
                    continue;
                }
                if under(path, &key) {
                    report.attention = true;
                    report.record(
                        &key,
                        Status::Skipped,
                        " — incoming shortcuts cannot be verified",
                    )?;
                } else if under(&key, path) {
                    report.record(&key, Status::Skipped, "")?;
                }
            }
            for (name, item) in listing.items {
                let key = child(&name);
                if snapshot.local.contains(&key) {
                    continue;
                }
                if !under(&key, path) && !under(path, &key) {
                    continue;
                }
                if item.folder {
                    dirs.push(key.clone());
                }
                let absolute = scope::absolute(&snapshot.selected, &key)?;
                if snapshot.pins.contains_key(&absolute) {
                    listed_pins.insert(absolute.clone());
                }
                if !under(&key, path) {
                    continue;
                }
                found = true;
                if item.folder
                    && !snapshot.files.contains_key(&key)
                    && !snapshot.ranges.contains_key(&key)
                {
                    continue;
                }
                let info = snapshot.files.get(&key);
                if info.is_some() || snapshot.ranges.contains_key(&key) {
                    seen.insert(key.clone());
                }
                let mut detail = String::new();
                let status = match info {
                    Some(copy) => inspect(
                        root,
                        copy,
                        Some(&item),
                        listing.hashes.get(&name),
                        details.then_some(&mut detail),
                    ),
                    None if item.folder => Status::Changed,
                    None if snapshot.pinned(&absolute) => Status::Incomplete,
                    None => match snapshot.ranges.get(&key) {
                        Some(versions)
                            if versions.len() == 1 && item.version.as_ref() == versions.first() =>
                        {
                            Status::Partial
                        }
                        Some(_) => Status::Changed,
                        None => Status::Online,
                    },
                };
                if let Some(copy) = info
                    && copy.state != "clean"
                {
                    let version = if copy.version == item.version {
                        "base matches"
                    } else {
                        "destination changed or occupied"
                    };
                    write!(detail, " ({}, {version})", copy.state)?;
                }
                report.record(&key, status, &detail)?;
                if info.is_some()
                    && snapshot.ranges.get(&key).is_some_and(|versions| {
                        item.folder
                            || versions.len() != 1
                            || item.version.as_ref() != versions.first()
                    })
                {
                    report.attention = true;
                    writeln!(report.lines, "Preview version changed\t{key:?}")?;
                }
                progress.entries.fetch_add(1, Relaxed);
            }
        }
        for key in snapshot.files.keys().chain(snapshot.ranges.keys()) {
            // A new shortcut at a previously ordinary path must not hide the
            // original journal or pins. Only local-only trees are out of scope.
            if excluded(key, &snapshot.local)
                && snapshot.files.get(key).is_none_or(|f| f.state == "clean")
            {
                continue;
            }
            if seen.insert(key.clone()) {
                let (status, detail) = match snapshot.files.get(key) {
                    Some(info) => (
                        inspect(root, info, None, None, None),
                        format!(" ({}, not listed online)", info.state),
                    ),
                    None => (Status::Missing, String::new()),
                };
                report.record(key, status, &detail)?;
            }
        }
        for (key, state) in &snapshot.jobs {
            report.attention = true;
            writeln!(report.lines, "Journal: {state}\t{key:?}")?;
        }
        for (key, complete) in &snapshot.pins {
            let Ok(pin) = scope::relative(&snapshot.selected, key) else {
                if !complete {
                    report.attention = true;
                    writeln!(
                        report.lines,
                        "Incomplete inherited pin (drive path)\t{key:?} — switch to the original selection to retry pinning."
                    )?;
                }
                continue;
            };
            if excluded(pin, &snapshot.local) {
                continue;
            }
            if !complete {
                report.attention = true;
                writeln!(
                    report.lines,
                    "Incomplete pin\t{pin:?} — check the sync queue and retry pinning."
                )?;
            } else if pin != "/" && !listed_pins.contains(key) {
                report.attention = true;
                writeln!(report.lines, "Pin not listed online\t{pin:?}")?;
            }
        }
        ensure!(
            found || !seen.is_empty() || report.attention,
            "Path not listed online or in the cache"
        );
        progress.phase.store(3, Relaxed);
        ensure!(
            *snapshot == Snapshot::load(root, path)?,
            "Cache changed during verification. Retry when activity settles."
        );
        report.finish(path)
    }
}

#[test]
fn progress_continues_during_a_stalled_listing() {
    let progress = Progress::default();
    let (guard, stop) = mpsc::channel();
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        let guard = guard;
        s.spawn(|| {
            progress.watch(stop, Duration::from_millis(5), |_, a, b| {
                let _ = tx.send((a, b));
            })
        });
        for _ in 0..2 {
            assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), (0, 0));
        }
        drop(guard);
    });
}
