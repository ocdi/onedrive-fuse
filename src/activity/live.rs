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

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        CURRENT.replace(self.previous.take());
        self.live.files.lock().remove(&self.id);
    }
}

impl Live {
    pub(crate) fn start(
        &self,
        path: &str,
        upload: bool,
        total: u64,
        offset: u64,
        partial: bool,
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
            assert!(!counters.summary().contains("private"));
            assert_eq!(snapshot(&other)?, serde_json::json!([]));
        }
        assert_eq!(snapshot(&live)?, serde_json::json!([]));
        Ok(())
    }
}
