//! File names are available only on a separate, same-user socket.
use super::*;
use parking_lot::Mutex;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{Arc, atomic::AtomicBool},
    time::SystemTime,
};

pub(super) fn socket(dir: &File, name: &str) -> PathBuf {
    format!("/proc/self/fd/{}/{name}.sock", dir.as_raw_fd()).into()
}

pub(super) fn listen(path: &Path) -> Result<UnixListener> {
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(
            meta.file_type().is_socket(),
            "Unexpected transfer socket file"
        );
        fs::remove_file(path)?;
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
    download_id: Option<String>,
    cancelled: Arc<AtomicBool>,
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
    cancelled: Arc<AtomicBool>,
    live: &'a Live,
    id: u64,
    previous: Option<Arc<AtomicU64>>,
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Guard<'_> {
    pub(crate) fn check(&self) -> Result<()> {
        if self.cancelled.load(Relaxed) {
            return Err(std::io::Error::from_raw_os_error(libc::ECANCELED).into());
        }
        Ok(())
    }

    // Retire the ID before the final check so a successful cancel can
    // never race publication of the staging file.
    pub(crate) fn finish(self) -> Result<()> {
        self.live.files.lock().remove(&self.id);
        self.check()
    }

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
        let cancelled = Arc::new(AtomicBool::new(false));
        // Never match a stale button after a remount or a retry of the same path.
        let download_id = full_download.and_then(|_| {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).ok()?;
            Some(format!("{:032x}", u128::from_be_bytes(bytes)))
        });
        let done = Arc::new(AtomicU64::new(offset));
        let at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.files.lock().insert(
            id,
            Entry {
                download_id,
                cancelled: cancelled.clone(),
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
            cancelled,
            live: self,
            id,
            previous: CURRENT.replace(Some(done)),
            _local: Default::default(),
        }
    }

    pub(super) fn cancel(&self, mut client: UnixStream) -> Result<()> {
        ensure!(
            rustix::net::sockopt::socket_peercred(&client)?.uid == rustix::process::getuid(),
            "Unexpected cancellation client"
        );
        client.set_read_timeout(Some(Duration::from_millis(50)))?;
        let mut id = [0; 32];
        client.read_exact(&mut id)?;
        let id = std::str::from_utf8(&id)?;
        let found = {
            let files = self.files.lock();
            let entry = files
                .values()
                .find(|e| e.download_id.as_deref() == Some(id));
            if let Some(e) = entry {
                e.cancelled.store(true, Relaxed);
            }
            entry.is_some()
        };
        client.set_nonblocking(true)?;
        client.write_all(&[u8::from(found)])?;
        Ok(())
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
                "download_id": e.download_id,
                "cancelling": e.cancelled.load(Relaxed),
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
    fn cancellation_only_targets_one_active_download() -> Result<()> {
        let live = Live::default();
        let cancel = |id: &str| -> Result<u8> {
            let (server, mut client) = UnixStream::pair()?;
            client.write_all(id.as_bytes())?;
            live.cancel(server)?;
            let mut reply = [0];
            client.read_exact(&mut reply)?;
            Ok(reply[0])
        };
        let first = live.download("/clip.mp4", 100);
        let rows = snapshot(&live)?;
        let id = rows[0]["download_id"].as_str().unwrap();
        let second = live.download("/clip.mp4", 100);
        let range = live.start("/clip.mp4", false, 100, 0, false);
        assert!(snapshot(&live)?[0]["download_id"].is_null());
        assert_eq!(cancel(id)?, 1);
        assert!(first.check().is_err());
        range.check()?;
        drop(range);
        second.finish()?;
        let err = first.finish().unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
            Some(libc::ECANCELED)
        );
        let retry = live.download("/clip.mp4", 100);
        assert_eq!(cancel(id)?, 0);
        retry.finish()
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
