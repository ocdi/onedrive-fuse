//! Per-mount counters served on demand over a socket in the private state directory.
use anyhow::{Result, ensure};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::{
    fs::FileTypeExt,
    net::{UnixListener, UnixStream},
};
use std::path::{Path, PathBuf};
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering::Relaxed},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

static START: LazyLock<Instant> = LazyLock::new(Instant::now);
mod live;
pub(crate) use live::Live;
// The private queue can match a live operation to its SQLite row without
// exposing paths in the activity report or writing progress to disk.
#[derive(Default)]
pub(crate) struct PinProgress {
    // Used only for matching duplicate requests; never sent over the socket.
    pub path: String,
    pub row: i64,
    pub total: usize,
    pub ready: usize,
    pub failed: usize,
}
static NETWORK: AtomicU64 = AtomicU64::new(0);
pub(crate) static RETRIES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HITS: AtomicU64 = AtomicU64::new(0);
pub(crate) static MISSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static UPLOAD: Transfers = Transfers::new();
pub(crate) static DOWNLOAD: Transfers = Transfers::new();
pub(crate) static THUMBNAIL_BYTES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn network(online: bool) {
    NETWORK.store(if online { 1 } else { 2 }, Relaxed);
}

pub(crate) struct Transfers {
    active: AtomicU64,
    remaining: AtomicU64,
    transferred: AtomicU64,
}
pub(crate) struct Transfer<'a>(&'a Transfers, u64);
impl Transfers {
    const fn new() -> Self {
        Self {
            active: AtomicU64::new(0),
            remaining: AtomicU64::new(0),
            transferred: AtomicU64::new(0),
        }
    }
    pub fn start(&self, size: u64) -> Transfer<'_> {
        self.active.fetch_add(1, Relaxed);
        self.remaining.fetch_add(size, Relaxed);
        Transfer(self, size)
    }
    fn summary(&self) -> String {
        format!(
            "{} active, {} bytes remaining, {} bytes transferred",
            self.active.load(Relaxed),
            self.remaining.load(Relaxed),
            self.transferred.load(Relaxed)
        )
    }
}
impl Transfer<'_> {
    pub fn advance(&mut self, n: u64) {
        let n = n.min(self.1);
        self.1 -= n;
        self.0.remaining.fetch_sub(n, Relaxed);
        self.0.transferred.fetch_add(n, Relaxed);
        live::advance(n);
    }
}
impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        self.0.remaining.fetch_sub(self.1, Relaxed);
        self.0.active.fetch_sub(1, Relaxed);
    }
}

fn snapshot(delta: Option<&crate::delta::Wake>) -> String {
    let link = match NETWORK.load(Relaxed) {
        1 => "reachable",
        2 => "connection failed",
        _ => "no requests",
    };
    let hits = HITS.load(Relaxed);
    let total = hits + MISSES.load(Relaxed);
    let mut report = format!(
        "Mounted for {}s | Graph: {link} | Retries: {}\nUploads: {}\nDownloads: {}\nCache hits: {hits}/{total} ({:.1}%)\n",
        START.elapsed().as_secs(),
        RETRIES.load(Relaxed),
        UPLOAD.summary(),
        DOWNLOAD.summary(),
        100.0 * hits as f64 / total.max(1) as f64
    );
    let previews = THUMBNAIL_BYTES.load(Relaxed);
    if previews != 0 {
        report.push_str(&format!("Thumbnail bytes: {previews}\n"));
    }
    if let Some(line) = delta.and_then(crate::delta::Wake::report) {
        report.push_str(&line);
    }
    report
}

fn socket(dir: &File) -> PathBuf {
    format!("/proc/self/fd/{}/activity.sock", dir.as_raw_fd()).into()
}

pub struct Server(
    File,
    Option<mpsc::Sender<()>>,
    Option<thread::JoinHandle<()>>,
    Option<mpsc::Sender<()>>,
    Option<thread::JoinHandle<()>>,
);
impl Server {
    pub fn start(state: &Path, mount: &crate::fs::Mount) -> Result<Self> {
        let delta = mount.delta.as_ref().map(|w| w.wake.clone());
        let cache = mount.cache.clone();
        let auth = mount.auth_reporter();
        let reconnecting = mount.reconnect_reporter();
        let listings = mount.listing_reporter();
        let reads = mount.reads.reporter();
        let shared = mount.shared_reads.as_ref().map(|reads| reads.reporter());
        LazyLock::force(&START);
        let dir = File::open(state)?;
        let path = socket(&dir);
        if let Ok(meta) = path.symlink_metadata() {
            ensure!(
                meta.file_type().is_socket(),
                "Unexpected file at activity socket"
            );
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        let details_path = live::socket(&dir, "transfers");
        let details = live::listen(&details_path).ok();
        let cancel_path = live::socket(&dir, "cancel-download");
        let cancel = live::listen(&cancel_path).ok();
        let (tx, rx) = mpsc::channel();
        // Never delay a tray request behind cache database writes or unlinks.
        let (stop, maintenance) = mpsc::channel::<()>();
        let storage = cache.clone();
        let cleanup = thread::Builder::new()
            .name("onedrive-space".into())
            .spawn(move || {
                let mut last_pressure = Instant::now();
                while matches!(
                    maintenance.recv_timeout(Duration::from_secs(1)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    if let Err(err) = storage.flush_buffered_times() {
                        storage.record_save_error(&err);
                        event!("timestamp batch failed; retrying");
                    }
                    let _ = storage.flush_times();
                    if last_pressure.elapsed() < Duration::from_secs(5) {
                        continue;
                    }
                    last_pressure = Instant::now();
                    if storage.relieve_pressure().is_err() {
                        event!("local cache pressure check failed");
                    }
                }
            })?;
        let worker = thread::Builder::new()
            .name("onedrive-stats".into())
            .spawn(move || {
                while matches!(
                    rx.recv_timeout(Duration::from_millis(200)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    if let Some(listener) = &cancel
                        && let Ok((client, _)) = listener.accept()
                    {
                        let _ = cache.live.cancel(client);
                    }
                    if let Some(listener) = &details
                        && let Ok((client, _)) = listener.accept()
                    {
                        let _ = cache.live.send(client);
                    }
                    if let Ok((mut client, _)) = listener.accept() {
                        let _ = client.set_nonblocking(true);
                        let mut report = snapshot(delta.as_deref());
                        if let Some(line) = reconnecting() {
                            report.push_str(line);
                        }
                        if let Ok(space) = cache.space_report() {
                            report.push_str(&space);
                        }
                        if let Some(p) = cache.pin_progress.lock().as_ref() {
                            report.push_str(&format!(
                                "Pin: {} {} {} {}\n",
                                p.row, p.ready, p.total, p.failed
                            ));
                        }
                        if let Some(issue) = auth() {
                            report.push_str(issue.line());
                            report.push('\n');
                        }
                        report.push_str(&reads());
                        if let Some(line) = listings() {
                            report.push_str(&line);
                        }
                        if let Some(shared) = &shared {
                            report.push_str(&shared());
                        }
                        let _ = client.write_all(report.as_bytes());
                    }
                }
                if details.is_some() {
                    let _ = fs::remove_file(details_path);
                }
                if cancel.is_some() {
                    let _ = fs::remove_file(cancel_path);
                }
            })?;
        Ok(Self(dir, Some(tx), Some(worker), Some(stop), Some(cleanup)))
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.1.take();
        self.3.take();
        let _ = self.2.take().unwrap().join();
        let _ = self.4.take().unwrap().join();
        let _ = fs::remove_file(socket(&self.0));
    }
}

pub fn read(state: &Path) -> Result<String> {
    let dir = File::open(state)?;
    let stream = UnixStream::connect(socket(&dir))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut text = String::new();
    stream.take(4096).read_to_string(&mut text)?;
    Ok(text)
}
