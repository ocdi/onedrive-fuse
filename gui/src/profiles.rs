//! Observe the existing CLI without taking the mount lock, signing in, or
//! running cache recovery. All filesystem and socket I/O runs off the UI thread.
use crate::auth_status::{self, Issue};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use rustix::{fs::OFlags, net::sockopt::socket_peercred, process::getuid};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum Status {
    #[default]
    Stopped,
    Idle,
    Busy,
    Waiting,
    Error,
}

impl Status {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Stopped => "media-playback-stop-symbolic",
            Self::Idle => "object-select-symbolic",
            Self::Busy => "view-refresh-symbolic",
            Self::Waiting => "document-save-symbolic",
            Self::Error => "dialog-warning-symbolic",
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Snapshot {
    pub archived: BTreeSet<String>,
    pub migration: Option<String>,
    pub profiles: Vec<Profile>,
    pub folders: Vec<PathBuf>,
}

impl Snapshot {
    pub fn starting(&self) -> bool {
        self.profiles.iter().any(|p| p.starting.is_some())
    }

    // systemd Type=exec returns before sign-in. Even activity.sock can
    // appear just before FUSE publishes the mount in /proc/self/mountinfo.
    pub fn track_starts(&mut self, previous: &Self, now: Instant) -> Vec<String> {
        let mut delayed = Vec::new();
        for old in &previous.profiles {
            let Some(started) = old.starting else {
                continue;
            };
            let Some(p) = self.profiles.iter_mut().find(|p| p.name == old.name) else {
                continue;
            };
            let elapsed = now.duration_since(started);
            // The first scan can land between creation of index.sqlite and
            // its tables, or while the socket is being bound. Keep the last
            // complete row briefly and retry at the startup interval.
            if p.managed
                && p.mount == old.mount
                && p.problem.is_some()
                && old.problem.is_none()
                && p.auth_issue().is_none()
                && elapsed < Duration::from_secs(2)
            {
                p.clone_from(old);
                continue;
            }
            let mounted = p.live.is_some()
                && p.mount
                    .as_ref()
                    .is_none_or(|path| self.folders.contains(path));
            if mounted
                || !p.managed
                || p.problem.is_some()
                || (p.auth_issue().is_some() && p.auth_issue() != old.auth_issue())
            {
                continue;
            }
            if elapsed >= Duration::from_secs(30) {
                if p.auth_issue().is_none() {
                    delayed.push(p.label().to_owned());
                }
            } else {
                p.starting = Some(started);
            }
        }
        delayed
    }

    pub fn status(&self) -> Status {
        if self.migration.is_some() {
            return Status::Error;
        }
        let folders = if self.folders.is_empty() {
            Status::Stopped
        } else {
            Status::Idle
        };
        self.profiles
            .iter()
            .map(Profile::status)
            .max()
            .unwrap_or_default()
            .max(folders)
    }

    pub fn summary(&self) -> String {
        let status = self.status();
        if let Some(issue) = self
            .profiles
            .iter()
            .filter_map(Profile::auth_issue)
            .find(|i| !i.is_temporary() || status != Status::Error)
        {
            return issue.title().into();
        }
        let active = self
            .profiles
            .iter()
            .filter(|p| p.live.is_some())
            .count()
            .max(self.folders.len());
        match status {
            Status::Stopped if self.profiles.is_empty() => "No profiles yet".into(),
            Status::Stopped => "No active mounts".into(),
            Status::Idle if active == 1 => "1 active mount".into(),
            Status::Idle => format!("{active} active mounts"),
            Status::Busy if self.starting() => "Starting service…".into(),
            Status::Busy if self.profiles.iter().any(|p| p.stopping) => {
                "Waiting for service".into()
            }
            Status::Busy => "Syncing files".into(),
            Status::Waiting => "Offline or waiting to sync".into(),
            Status::Error => "Needs attention".into(),
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Profile {
    pub name: Option<String>,
    pub is_default: bool,
    pub configured: bool,
    pub removal_identity: String,
    pub managed: bool,
    pub update_service: bool,
    pub starting: Option<Instant>,
    pub stopping: bool,
    pub applying: bool,
    pub can_install: bool,
    pub kind: &'static str,
    pub mount: Option<PathBuf>,
    pub web_url: Option<String>,
    pub state: Option<PathBuf>,
    pub live: Option<Activity>,
    pub startup_issue: Option<Issue>,
    pub unsynced: i64,
    pub incomplete_pins: i64,
    pub cancelled: i64,
    pub conflicts: i64,
    pub shared_recovery: usize,
    pub problem: Option<String>,
}

impl Profile {
    pub fn auth_issue(&self) -> Option<Issue> {
        self.live.as_ref().map_or(self.startup_issue, |a| a.auth)
    }

    pub fn folder(&self, snapshot: &Snapshot) -> Option<&PathBuf> {
        self.mount
            .as_ref()
            .filter(|path| self.live.is_some() && snapshot.folders.contains(path))
    }

    pub fn removal_title(&self) -> String {
        let mut title = format!("Remove profile “{}”?", self.label());
        if let Some(folder) = &self.mount {
            title.push_str(&format!("\n{}", folder.display()));
        }
        title
    }

    pub fn removal_blocker(&self) -> Option<&'static str> {
        if self.starting.is_some() || self.stopping || self.applying {
            Some("Wait for the profile operation to finish.")
        } else if self.managed {
            Some("Stop the service and choose Disable startup before removing this profile.")
        } else if self.live.is_some() {
            Some("Unmount the profile before removing it.")
        } else if !self.configured || self.state.is_none() || self.problem.is_some() {
            Some("Cannot verify the profile. Check its configuration and sync journal.")
        } else if self.shared_recovery != 0 {
            Some(
                "Recover the shared edits first. Run status for this profile to locate the recovery copies. Verify each copy, then move its entire edit folder, including info.json, out of shared-edits.",
            )
        } else if self.cancelled != 0 {
            Some(
                "Review cancelled deletes in Sync status and retry 24 hours after the last cancellation.",
            )
        } else if self.unsynced != 0
            || self.conflicts != 0
            || self.incomplete_pins != 0
            || self.auth_issue().is_some()
        {
            Some(
                "Resolve outstanding issues in Sync status. If the list is empty, check previously selected drive folders.",
            )
        } else {
            None
        }
    }

    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or("Default")
    }

    pub fn status(&self) -> Status {
        if self.problem.is_some() || self.conflicts > 0 || self.shared_recovery > 0 {
            return Status::Error;
        }
        if let Some(issue) = self.auth_issue() {
            return if issue.is_temporary() {
                Status::Waiting
            } else {
                Status::Error
            };
        }
        if self.stopping || self.starting.is_some() {
            return Status::Busy;
        }
        match &self.live {
            Some(a)
                if matches!(
                    a.space,
                    Some(DiskSpace::Critical | DiskSpace::CriticalDeferred)
                ) =>
            {
                Status::Error
            }
            Some(a) if a.space.is_some() => Status::Waiting,
            Some(a) if a.disconnected || a.offline || a.reconnecting => Status::Waiting,
            Some(a) if a.pin.is_some() || a.uploads > 0 || a.downloads > 0 => Status::Busy,
            Some(_) if self.incomplete_pins > 0 => Status::Waiting,
            _ if self.unsynced > 0 => Status::Waiting,
            Some(_) => Status::Idle,
            None => Status::Stopped,
        }
    }

    pub fn connection(&self) -> String {
        if self.starting.is_some()
            || self.stopping
            || self.problem.is_some()
            || self.auth_issue().is_some()
            || self.shared_recovery > 0
        {
            return self.description();
        }
        match &self.live {
            None => "Stopped",
            Some(a) if a.reconnecting => "Reconnecting",
            Some(a) if a.offline => "Offline",
            Some(a) if a.disconnected => "Connection failed",
            Some(_) => "Mounted",
        }
        .into()
    }

    pub fn description(&self) -> String {
        if self.starting.is_some() {
            return "Starting service…".into();
        }
        if self.stopping {
            return "Waiting for service…".into();
        }
        if let Some(problem) = &self.problem {
            return problem.clone();
        }
        if self.shared_recovery > 0 {
            return "Shared file recovery · run pilvora status".into();
        }
        if let Some(issue) = self.auth_issue()
            && (!issue.is_temporary() || self.conflicts == 0)
        {
            return issue.title().into();
        }
        if self.conflicts == 1 {
            return "1 edit to review".into();
        }
        if self.conflicts > 1 {
            return format!("{} edits to review", self.conflicts);
        }
        if let Some(a) = &self.live {
            if let Some(space) = a.space {
                let mut text = space.message().to_owned();
                if a.offline {
                    text.push_str(" · Offline");
                } else if a.reconnecting {
                    text.push_str(" · Reconnecting");
                } else if a.disconnected {
                    text.push_str(" · Connection failed");
                }
                if a.uploads > 0 || a.downloads > 0 {
                    text.push_str(&format!(" · ↑ {}   ↓ {}", a.uploads, a.downloads));
                }
                return text;
            }
            if a.reconnecting {
                return "Reconnecting · Check sync status".into();
            }
            if a.offline || a.disconnected {
                return if a.offline {
                    "Offline"
                } else {
                    "Connection failed"
                }
                .into();
            }
            if a.pin.is_some() {
                return "Keeping files offline".into();
            }
            if a.uploads > 0 || a.downloads > 0 {
                return format!("↑ {}   ↓ {}", a.uploads, a.downloads);
            }
        }
        if self.unsynced > 0 {
            return format!("{} unsynced", self.unsynced);
        }
        if self.live.is_some() {
            "Mounted"
        } else {
            "Stopped"
        }
        .into()
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum DiskSpace {
    Deferred,
    LowDeferred,
    CriticalDeferred,
    Low,
    Critical,
}

impl DiskSpace {
    pub fn message(self) -> &'static str {
        match self {
            Self::LowDeferred => "Low local disk space · Offline copies may be out of date",
            Self::CriticalDeferred => {
                "Local disk nearly full · Offline copies may be out of date · Free space before saving"
            }
            Self::Deferred => {
                "Offline copies may be out of date · Free local disk space to update them"
            }
            Self::Low => "Low local disk space · Free space to resume offline downloads",
            Self::Critical => "Local disk nearly full · Free space before saving",
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Activity {
    pub(crate) peer_pid: Option<i32>,
    pub thumbnail_bytes: u64,
    pub space: Option<DiskSpace>,
    auth: Option<Issue>,
    uploads: u64,
    downloads: u64,
    disconnected: bool,
    reconnecting: bool,
    pub(crate) offline: bool,
    pub sent: u64,
    pub received: u64,
    pub delta: Option<String>,
    pub pin: Option<Pin>,
}

#[derive(Clone, PartialEq)]
pub struct Pin {
    pub row: i64,
    pub caption: String,
}

impl Pin {
    fn parse(line: &str) -> Option<Self> {
        let mut parts = line.strip_prefix("Pin: ")?.split_whitespace();
        let row = parts.next()?.parse().ok()?;
        let ready: usize = parts.next()?.parse().ok()?;
        let total: usize = parts.next()?.parse().ok()?;
        let failed: usize = parts.next()?.parse().ok()?;
        if parts.next().is_some() || ready.checked_add(failed)? > total {
            return None;
        }
        let mut caption = if total == 0 {
            "Scanning for offline use…".into()
        } else {
            format!("Downloading for offline use · {ready}/{total} files ready")
        };
        if failed > 0 {
            caption.push_str(&format!(" · {failed} failed"))
        }
        Some(Self { row, caption })
    }
}

// The optional line is absent on older clients and mounts without polling.
// A failed check keeps the timestamp of the last successful one.
fn delta_caption(line: &str) -> Option<String> {
    use gtk::glib::DateTime;
    let (last, phase) = line
        .strip_prefix("Delta: last success ")?
        .split_once(" | ")?;
    let last = if last == "never" {
        "No successful delta check yet".to_owned()
    } else {
        let local = DateTime::from_iso8601(last, None).ok()?.to_local().ok()?;
        let today = DateTime::now_local().ok()?.ymd() == local.ymd();
        let time = local
            .format(if today { "%H:%M:%S" } else { "%x %H:%M:%S" })
            .ok()?;
        format!("Last delta check {time}")
    };
    let duration = |s: &str| {
        let seconds = s.strip_suffix('s')?.parse::<f64>().ok()?;
        if !seconds.is_finite() || seconds <= 0. {
            return None;
        }
        Some(if seconds % 60. == 0. {
            format!("{} min", seconds / 60.)
        } else {
            format!("{seconds} s")
        })
    };
    let detail = if phase == "checking" {
        "Checking…".into()
    } else if let Some(delay) = phase.strip_prefix("retry delay ") {
        format!("Check failed · Retry delay {}", duration(delay)?)
    } else {
        format!("Interval {}", duration(phase.strip_prefix("interval ")?)?)
    };
    Some(format!("{last}    ·    {detail}"))
}

impl Activity {
    fn parse(text: &str) -> Result<Self> {
        let mut lines = text.lines();
        let header = lines
            .next()
            .filter(|s| s.starts_with("Mounted for ") && s.contains(" | Graph: "))
            .context("Missing connection status")?;
        let transfers = |line: Option<&str>, prefix: &str| -> Result<(u64, u64)> {
            let line = line
                .and_then(|s| s.strip_prefix(prefix))
                .context("Missing transfer status")?;
            let count = line.split_once(" active,").context("Missing count")?.0;
            let bytes = line
                .rsplit_once(", ")
                .and_then(|(_, s)| s.strip_suffix(" bytes transferred"))
                .context("Missing transfer size")?;
            Ok((count.parse()?, bytes.parse()?))
        };
        let (uploads, sent) = transfers(lines.next(), "Uploads: ")?;
        let (downloads, received) = transfers(lines.next(), "Downloads: ")?;
        Ok(Self {
            peer_pid: None,
            thumbnail_bytes: lines
                .clone()
                .find_map(|line| line.strip_prefix("Thumbnail bytes: ")?.parse().ok())
                .unwrap_or_default(),
            uploads,
            downloads,
            sent,
            received,
            auth: lines.clone().find_map(Issue::parse),
            space: {
                let deferred = lines.clone().any(|line| line == "Local space: deferred");
                lines
                    .clone()
                    .find_map(|line| match line {
                        "Local space: low" => Some(if deferred {
                            DiskSpace::LowDeferred
                        } else {
                            DiskSpace::Low
                        }),
                        "Local space: critical" => Some(if deferred {
                            DiskSpace::CriticalDeferred
                        } else {
                            DiskSpace::Critical
                        }),
                        _ => None,
                    })
                    .or(deferred.then_some(DiskSpace::Deferred))
            },
            pin: lines.clone().find_map(Pin::parse),
            delta: lines.clone().find_map(delta_caption),
            disconnected: header.contains("Graph: connection failed"),
            reconnecting: lines
                .clone()
                .any(|line| matches!(line, "Write-back: reconnecting" | "Network: reconnecting")),
            offline: false,
        })
    }

    pub(crate) fn read(dir: &File) -> Result<Option<Self>> {
        // Match the CLI's short path even if the state directory name is long.
        let path = format!("/proc/self/fd/{}/activity.sock", dir.as_raw_fd());
        let stream = match UnixStream::connect(path) {
            Ok(stream) => stream,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        let peer = socket_peercred(&stream)?;
        ensure!(peer.uid == getuid(), "Unexpected activity socket owner");
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut text = String::new();
        stream.take(4096).read_to_string(&mut text)?;
        let mut live = Self::parse(&text)?;
        live.peer_pid = Some(peer.pid.as_raw_pid());
        // The socket's "no requests" also occurs before the first online read.
        // Only report explicit offline mode if the serving process requested it.
        live.offline = process_offline(peer.pid.as_raw_pid()).unwrap_or_default();
        Ok(Some(live))
    }
}

pub(crate) fn process_offline(pid: i32) -> Result<bool> {
    let args = fs::read(format!("/proc/{pid}/cmdline")).context("Cannot verify mount mode.")?;
    ensure!(!args.is_empty(), "Cannot verify mount mode.");
    Ok(args.split(|b| *b == 0).any(|arg| arg == b"--offline"))
}

pub const PACKAGE: &str = "/usr/bin/pilvora";

fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

// A private copy needs migration even if it currently matches. A linked
// service can still be running the old inode after a package upgrade.
fn needs_update(link: &Path, package: &Path, unit: &str, peer: Option<&Path>) -> bool {
    let Some(installed) = identity(package) else {
        return false;
    };
    if fs::read_link(link).as_deref().ok() != Some(package) {
        return true;
    }
    // The same profile can be mounted manually while its service is stopped.
    // Check the peer's systemd cgroup without launching systemctl on each scan.
    peer.is_some_and(|proc| {
        identity(&proc.join("exe")).is_some_and(|id| id != installed)
            && fs::read_to_string(proc.join("cgroup")).is_ok_and(|groups| {
                groups.lines().any(|line| {
                    (line.starts_with("0::") || line.contains(":name=systemd:"))
                        && line.rsplit('/').next() == Some(unit)
                })
            })
    })
}

#[derive(Default, Deserialize)]
struct Config {
    client_id: Option<String>,
    tenant: Option<String>,
    mountpoint: Option<PathBuf>,
    state: Option<PathBuf>,
    drive_id: Option<String>,
    link_target: Option<toml::Table>,
    local: Option<PathBuf>,
    #[serde(default)]
    remember: bool,
}

pub use crate::profile_layout::valid_name;

pub(crate) fn private_file(path: &Path) -> Result<String> {
    Ok(read_private(path)?.0)
}

fn read_private(path: &Path) -> Result<(String, fs::Metadata)> {
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == getuid().as_raw()
            && meta.mode() & 0o022 == 0
            && meta.len() <= 1024 * 1024,
        "Unexpected profile file"
    );
    Ok((io::read_to_string(file)?, meta))
}

pub(crate) fn profile_client_id(path: &Path) -> Option<String> {
    let config: Config = toml::from_str(&private_file(path).ok()?).ok()?;
    if config.local.is_some() {
        return None;
    }
    config.client_id
}

pub(crate) fn config_home() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(dir);
    }
    Ok(std::env::home_dir()
        .context("Missing home directory")?
        .join(".config"))
}

// Skip full counts on unchanged caches, including stopped profiles. In WAL
// mode committed edits can appear in the log before the main database changes.
#[derive(PartialEq)]
struct Stamp(u64, u64, std::time::SystemTime);

fn stamp(path: &Path) -> io::Result<Option<Stamp>> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => Ok(Some(Stamp(m.ino(), m.len(), m.modified()?))),
        Ok(_) => Err(io::Error::other("Unexpected journal file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

struct Counts {
    db: Stamp,
    wal: Option<Stamp>,
    summary: Journal,
    checked: Instant,
}

#[derive(Clone, Default)]
struct Journal {
    available: bool,
    unsynced: i64,
    incomplete_pins: i64,
    cancelled: i64,
    conflicts: i64,
    web_url: Option<String>,
}

pub struct Paths {
    home: PathBuf,
    config: PathBuf,
    state: PathBuf,
    override_state: Option<PathBuf>,
    counts: HashMap<PathBuf, Counts>,
}

impl Paths {
    pub fn new() -> Result<Self> {
        let home = std::env::home_dir().context("Missing home directory")?;
        let config = config_home()?;
        let state = home.join(".local/state/pilvora");
        let override_state = std::env::var_os("PILVORA_STATE").map(PathBuf::from);
        Ok(Self {
            home,
            config,
            state,
            override_state,
            counts: HashMap::new(),
        })
    }

    fn journal(&mut self, dir: &Path) -> Result<Journal> {
        let path = dir.join("index.sqlite");
        let Some(db) = stamp(&path)? else {
            self.counts.remove(dir);
            return Ok(Journal::default());
        };
        let wal = stamp(&dir.join("index.sqlite-wal"))?;
        if let Some(old) = self.counts.get(dir)
            && old.db == db
            && old.wal == wal
            && (old.summary.cancelled == 0 || old.checked.elapsed() < Duration::from_secs(60))
        {
            return Ok(old.summary.clone());
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(Duration::from_millis(200))?;
        // Older clients have only a file journal. Read both counts from
        // one snapshot without putting any paths on the desktop bus.
        let tx = conn.unchecked_transaction()?;
        let mut totals: (i64, i64) = tx.query_row(
            "SELECT count(*),count(*) FILTER(WHERE state IN ('conflict','interrupted'))
             FROM files WHERE state!='clean'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        for table in [
            "pending_dirs",
            "pending_moves",
            "pending_deletes",
            "pending_times",
        ] {
            if !tx.table_exists(None, table)? {
                continue;
            }
            let (pending, conflicts): (i64, i64) = tx.query_row(
                &format!("SELECT count(*),count(*) FILTER(WHERE state='conflict') FROM {table}"),
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            totals.0 += pending;
            totals.1 += conflicts;
        }
        // An older client can switch folders without updating mount_web.
        let interrupted = tx.table_exists(None, "setup_pending")?
            && tx.query_row("SELECT EXISTS(SELECT 1 FROM setup_pending)", [], |row| {
                row.get::<_, bool>(0)
            })?;
        let web_url = if !interrupted && tx.table_exists(None, "mount_web")? {
            tx.query_row(
                "SELECT url FROM mount_web JOIN mount_scope USING(singleton,identity)
                 WHERE length(url) <= 8192",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .filter(|url| crate::online::browser_url(url))
        } else {
            None
        };
        let summary = Journal {
            available: true,
            unsynced: totals.0,
            incomplete_pins: if tx.table_exists(None, "pins")?
                && tx.table_exists(None, "mount_scope")?
            {
                tx.query_row("WITH selected(root) AS (SELECT coalesce((SELECT path FROM mount_scope LIMIT 1),'/'))
                SELECT count(*) FROM pins, selected WHERE complete IN (0,2)
                AND (path=root OR instr(path,rtrim(root,'/')||'/')=1)",[],|row|row.get(0))?
            } else {
                0
            },
            cancelled: if tx.table_exists(None, "delete_notices")? {
                tx.query_row(
                    "SELECT count(*) FROM delete_notices
                     WHERE at>=unixepoch()-86400 AND instr(path,
                       coalesce((SELECT rtrim(path,'/') FROM mount_scope LIMIT 1),'')||'/')=1",
                    [],
                    |row| row.get(0),
                )?
            } else {
                0
            },
            conflicts: totals.1,
            web_url,
        };
        self.counts.insert(
            dir.to_owned(),
            Counts {
                db,
                wal,
                summary: summary.clone(),
                checked: Instant::now(),
            },
        );
        Ok(summary)
    }

    fn expand(&self, path: PathBuf) -> Result<PathBuf> {
        if let Ok(rest) = path.strip_prefix("~") {
            return Ok(self.home.join(rest));
        }
        ensure!(path.is_absolute(), "Expected an absolute path");
        Ok(path)
    }

    fn read_profile(&mut self, p: &mut Profile, package: Option<&Path>) -> Result<()> {
        let root = self.config.join("pilvora");
        let name = p.name.as_deref().context("Missing profile name")?;
        let path = root.join(format!("profiles/{name}.toml"));
        let unit = format!("pilvora@{name}.service");
        p.managed = private_file(&self.config.join("systemd/user").join(&unit))
            .is_ok_and(|s| s.starts_with("# Managed by pilvora service install\n"));
        p.kind = "Profile";
        p.configured = path.try_exists().context("Check configuration")?;
        let (cfg, config_meta): (Config, _) = if p.configured {
            let (text, meta) = read_private(&path).context("Check configuration")?;
            (
                toml::from_str(&text).context("Check configuration")?,
                Some(meta),
            )
        } else {
            (Config::default(), None)
        };
        p.kind = if cfg.local.is_some() {
            "Local"
        } else if cfg.link_target.is_some() {
            "Shared folder"
        } else if cfg.drive_id.is_some() {
            "SharePoint"
        } else {
            "OneDrive"
        };
        if p.configured && cfg.local.is_none() && cfg.link_target.is_none() {
            // Older mounts have no cached webUrl. Use the browser's session.
            p.web_url = Some(
                match (cfg.drive_id.as_ref(), cfg.tenant.as_deref()) {
                    (Some(_), _) => "https://www.microsoft365.com/launch/sharepoint",
                    (_, None | Some("common" | "consumers")) => {
                        "https://onedrive.live.com/?id=root"
                    }
                    _ => "https://www.microsoft365.com/launch/onedrive",
                }
                .into(),
            );
        }
        p.can_install = cfg.mountpoint.is_some() && (cfg.remember || cfg.local.is_some());
        let package = package.filter(|_| p.managed && p.can_install);
        let link = self
            .home
            .join(".local/lib/pilvora")
            .join(unit.trim_end_matches(".service"));
        p.update_service = package.is_some_and(|pkg| needs_update(&link, pkg, &unit, None));
        p.mount = cfg
            .mountpoint
            .map(|path| self.expand(path))
            .transpose()
            .context("Check mount path")?;
        // systemd units explicitly unset PILVORA_STATE.
        let configured = cfg
            .state
            .map(|path| self.expand(path))
            .transpose()
            .context("Check state directory")?;
        let state = self
            .override_state
            .as_ref()
            .filter(|_| !p.managed)
            .or(configured.as_ref())
            .unwrap_or(&self.state)
            .join("profiles")
            .join(name);
        if state.try_exists().context("Check state directory")? {
            let dir = File::options()
                .read(true)
                .custom_flags(OFlags::DIRECTORY.bits() as i32)
                .open(&state)
                .context("Check state directory")?;
            let meta = dir.metadata().context("Check state directory")?;
            ensure!(
                meta.is_dir() && meta.uid() == getuid().as_raw() && meta.mode() & 0o077 == 0,
                "Unsafe state directory"
            );
            p.live = Activity::read(&dir).context("Activity unavailable")?;
            if let (Some(pkg), Some(pid)) = (package, p.live.as_ref().and_then(|a| a.peer_pid)) {
                let peer = PathBuf::from(format!("/proc/{pid}"));
                p.update_service = needs_update(&link, pkg, &unit, Some(&peer));
            }
            if p.live.is_none() && p.managed && cfg.local.is_none() {
                p.startup_issue = auth_status::startup(&state);
            }
            // Archiving preserves the entire directory, including older journals
            // that this version cannot query.
            if !p.configured
                && let Ok(index) = state.join("index.sqlite").symlink_metadata()
                && index.is_file()
            {
                p.removal_identity = crate::profile_layout::archive_identity(&meta, &index);
            }
            let journal = self.journal(&state).context("Journal unavailable")?;
            p.shared_recovery = crate::shared_edits::retained(&state)
                .context("Shared edits unavailable")?
                .len();
            p.unsynced = journal.unsynced + p.shared_recovery as i64;
            p.incomplete_pins = journal.incomplete_pins;
            p.cancelled = journal.cancelled;
            p.conflicts = journal.conflicts;
            if cfg.local.is_none() && journal.web_url.is_some() {
                p.web_url = journal.web_url;
            }
            if let Some(config) = config_meta.filter(|_| journal.available) {
                let index = state
                    .join("index.sqlite")
                    .symlink_metadata()
                    .context("Journal unavailable")?;
                p.removal_identity = crate::setup_protocol::removal_identity(&config, &index);
            }
            p.state = journal.available.then_some(state);
        }
        Ok(())
    }

    pub fn scan(&mut self) -> Snapshot {
        let config = self.config.join("pilvora");
        let state = self.override_state.as_ref().unwrap_or(&self.state);
        let mut names = BTreeSet::new();
        let mut archived = BTreeSet::new();
        let migration = crate::profile_layout::check_legacy(&config, state)
            .err()
            .map(|e| e.to_string());
        let selected = crate::profile_layout::selected(&config).ok().flatten();
        for (root, configs) in [(&config, true), (state, false)] {
            let Ok(entries) = fs::read_dir(root.join("profiles")) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let name = if configs {
                    let Some(stem) = name.strip_suffix(".toml") else {
                        continue;
                    };
                    stem
                } else {
                    if let Some(name) = name
                        .strip_prefix(".archived-")
                        .filter(|name| valid_name(name))
                    {
                        archived.insert(name.to_owned());
                        continue;
                    }
                    if !entry.path().join("index.sqlite").exists() {
                        continue;
                    }
                    &name
                };
                if valid_name(name) {
                    names.insert(name.to_owned());
                }
            }
        }
        let package = std::env::current_exe()
            .ok()
            .filter(|exe| exe == Path::new("/usr/bin/pilvora-tray"))
            .map(|_| Path::new(PACKAGE));
        let profiles = names
            .into_iter()
            .map(|name| {
                let mut p = Profile {
                    is_default: selected.as_ref() == Some(&name),
                    name: Some(name),
                    ..Default::default()
                };
                // A bad profile must not prevent the rest of the menu updating.
                if let Err(e) = self.read_profile(&mut p, package) {
                    // Only expose the short context, never raw configuration or SQL errors.
                    p.problem = Some(e.to_string());
                }
                p
            })
            .collect();
        Snapshot {
            archived,
            migration,
            profiles,
            folders: mounted_folders(),
        }
    }
}

// Include ad-hoc command-line mounts even when there is no saved TOML file.
pub fn mounted_folders() -> Vec<PathBuf> {
    mounts().into_iter().map(|(_, path)| path).collect()
}

// Like CLI sharing, match the profile socket to the FUSE device's desktop
// listener. The activity socket alone can exist before the mount is ready.
pub fn setup_mount_ready(path: &Path, state: &Path) -> Result<bool> {
    Ok(verified_mount(path, state)?.is_some())
}

pub(crate) fn verified_mount(path: &Path, state: &Path) -> Result<Option<(u64, i32)>> {
    let uid = getuid();
    let owner = format!("user_id={}", uid.as_raw());
    let table = fs::read("/proc/self/mountinfo")?;
    for line in table
        .split(|&b| b == b'\n')
        .filter_map(|s| std::str::from_utf8(s).ok())
    {
        let Some((id, root)) = mount_entry(line, &owner) else {
            continue;
        };
        if root != path {
            continue;
        }
        let device = line
            .split_whitespace()
            .nth(2)
            .context("Missing FUSE device")?;
        let addr = SocketAddr::from_abstract_name(format!(
            "pilvora.actions.v1.{}.{device}",
            uid.as_raw()
        ))?;
        let dir = File::open(state)?;
        let activity =
            UnixStream::connect(format!("/proc/self/fd/{}/activity.sock", dir.as_raw_fd()))?;
        let actions = UnixStream::connect_addr(&addr)?;
        let profile = socket_peercred(&activity)?;
        let mounted = socket_peercred(&actions)?;
        // Check the visible mount again after both socket connections.
        let verified = profile.uid == uid
            && mounted.uid == uid
            && same_setup_mount(
                id,
                profile.pid.as_raw_pid(),
                mounted.pid.as_raw_pid(),
                crate::stopping::mount_id(path),
            );
        return Ok(verified.then_some((id, mounted.pid.as_raw_pid())));
    }
    Ok(None)
}

fn same_setup_mount(id: u64, profile_pid: i32, device_pid: i32, visible: Option<u64>) -> bool {
    profile_pid == device_pid && visible == Some(id)
}

pub fn mounts() -> Vec<(u64, PathBuf)> {
    let owner = format!("user_id={}", getuid().as_raw());
    let info = fs::read("/proc/self/mountinfo").unwrap_or_default();
    info.split(|b| *b == b'\n')
        .filter_map(|line| mount_entry(std::str::from_utf8(line).ok()?, &owner))
        .collect()
}

fn mount_entry(line: &str, owner: &str) -> Option<(u64, PathBuf)> {
    let (fields, options) = line.split_once(" - fuse pilvora ")?;
    if !options.split(',').any(|opt| opt == owner) {
        return None;
    }
    let mut fields = fields.split_whitespace();
    let id = fields.next()?.parse().ok()?;
    if fields.nth(2)? != "/" {
        return None;
    }
    Some((
        id,
        fields
            .next()?
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\")
            .into(),
    ))
}

#[cfg(test)]
mod tests;
