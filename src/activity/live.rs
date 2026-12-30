//! File names are available only on a separate, same-user socket.
use super::*;
use parking_lot::Mutex;
use std::{cell::RefCell, collections::BTreeMap, sync::Arc, time::SystemTime};

pub(super) fn socket(dir: &File) -> PathBuf {
    format!("/proc/self/fd/{}/transfers.sock", dir.as_raw_fd()).into()
}

pub(super) fn listen(dir: &File) -> Result<UnixListener> {
    let path = socket(dir);
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(
            meta.file_type().is_socket(),
            "Unexpected transfer socket file"
        );
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[derive(Default)]
pub(crate) struct Live {
    next: AtomicU64,
    files: Mutex<BTreeMap<u64, Entry>>,
}

struct Entry {
    full_download: Option<Instant>,
    path: String,
    upload: bool,
    at: u64,
    done: Arc<AtomicU64>,
    total: u64,
    partial: bool,
}

// Drive methods are synchronous. Route their byte callbacks to the current
// cache operation without exposing the file name to the Graph counters.
thread_local! {
    static CURRENT: RefCell<Option<Arc<AtomicU64>>> = const { RefCell::new(None) };
}

pub(super) fn advance(n: u64) {
    CURRENT.with_borrow(|slot| {
        if let Some(done) = slot {
            done.fetch_add(n, Relaxed);
        }
    });
}

pub(crate) struct Guard<'a> {
    live: &'a Live,
    id: u64,
    previous: Option<Arc<AtomicU64>>,
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Guard<'_> {
    /// Include cached video spans before the next gap, without counting
    /// them as network traffic in the mount's download statistics.
    pub(crate) fn resume_at(&self, offset: u64) {
        if let Some(entry) = self.live.files.lock().get(&self.id) {
            entry.done.store(offset, Relaxed);
        }
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        CURRENT.replace(self.previous.take());
        self.live.files.lock().remove(&self.id);
    }
}

impl Live {
    pub(crate) fn download(&self, path: &str, total: u64) -> Guard<'_> {
        self.register(path, false, total, 0, false, Some(Instant::now()))
    }

    pub(crate) fn start(
        &self,
        path: &str,
        upload: bool,
        total: u64,
        offset: u64,
        partial: bool,
    ) -> Guard<'_> {
        self.register(path, upload, total, offset, partial, None)
    }

    fn register(
        &self,
        path: &str,
        upload: bool,
        total: u64,
        offset: u64,
        partial: bool,
        full_download: Option<Instant>,
    ) -> Guard<'_> {
        let id = self.next.fetch_add(1, Relaxed);
        let done = Arc::new(AtomicU64::new(offset));
        let at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.files.lock().insert(
            id,
            Entry {
                full_download,
                path: path.into(),
                upload,
                at,
                done: done.clone(),
                total,
                partial,
            },
        );
        Guard {
            live: self,
            id,
            previous: CURRENT.replace(Some(done)),
            _local: Default::default(),
        }
    }

    pub(super) fn send(&self, mut client: UnixStream) -> Result<()> {
        ensure!(
            rustix::net::sockopt::socket_peercred(&client)?.uid == rustix::process::getuid(),
            "Unexpected transfer client"
        );
        client.set_nonblocking(true)?;
        let entries: Vec<_> = self.files.lock().values().rev().take(100).map(|e| {
            serde_json::json!({
                "path": e.path, "upload": e.upload, "at": e.at,
                "full_download_ms": e.full_download.map(|start| start.elapsed().as_millis() as u64),
                "done": e.done.load(Relaxed).min(e.total), "total": e.total, "partial": e.partial,
            })
        }).collect();
        client.write_all(&serde_json::to_vec(&entries)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(live: &Live) -> Result<serde_json::Value> {
        let (server, client) = UnixStream::pair()?;
        live.send(server)?;
        Ok(serde_json::from_reader(client)?)
    }

    #[test]
    fn progress_is_private_per_mount_and_removed_on_drop() -> Result<()> {
        let live = Live::default();
        let other = Live::default();
        let counters = Transfers::new();
        {
            let _download = live.start("/private\nfile", false, 100, 20, false);
            let mut download = counters.start(80);
            download.advance(10);
            {
                let _upload = other.start("/different", true, 150, 0, false);
                counters.start(150).advance(50);
                assert_eq!(snapshot(&other)?[0]["done"], 50);
            }
            download.advance(15);
            let rows = snapshot(&live)?;
            assert_eq!(rows.as_array().unwrap().len(), 1);
            assert_eq!(rows[0]["path"], "/private\nfile");
            assert_eq!(rows[0]["done"], 45);
            assert!(rows[0]["full_download_ms"].is_null());
            let full = live.download("/clip.mp4", 100);
            full.resume_at(40);
            advance(10);
            let rows = snapshot(&live)?;
            assert!(rows[0]["full_download_ms"].is_u64());
            assert_eq!(rows[0]["done"], 50);
            assert!(!counters.summary().contains("private"));
            assert_eq!(snapshot(&other)?, serde_json::json!([]));
        }
        assert_eq!(snapshot(&live)?, serde_json::json!([]));
        Ok(())
    }
}
