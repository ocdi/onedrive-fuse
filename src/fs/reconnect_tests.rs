use super::*;
use crate::drive::{UploadDeferred, Version};
use std::{fs, path::Path, sync::mpsc};

// A real write-back mount with a disposable backend. The probe waits on a
// channel so the test can inspect and replace saved bytes during the outage.
struct Intermittent {
    local: Local,
    online: std::sync::atomic::AtomicBool,
    probe: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
    attempts: Arc<AtomicU64>,
}

impl Drive for Intermittent {
    fn identity(&self) -> String {
        self.local.identity()
    }
    fn probe_connection(&self) -> Result<()> {
        self.probe.send(())?;
        self.resume.lock().recv_timeout(Duration::from_secs(10))?;
        self.online.store(true, Ordering::Release);
        Ok(())
    }
    fn list(&self, path: &str) -> Result<Listing> {
        if self.attempts.load(Ordering::Relaxed) > 0 && !self.online.load(Ordering::Acquire) {
            bail!("unexpected remote listing while reconnecting")
        }
        self.local.list(path)
    }
    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        if !self.online.load(Ordering::Acquire) {
            return Err(error(libc::ENETDOWN).context(UploadDeferred(Duration::ZERO)));
        }
        self.local.upload(path, version, source)
    }
    fn download(&self, path: &str, v: &Version, dest: &mut File) -> Result<()> {
        self.local.download(path, v, dest)
    }
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        self.local.read_range(path, item, offset, dest)
    }
    fn mkdir(&self, _: &str) -> Result<()> {
        unreachable!()
    }
    fn rename(&self, _: &str, _: &str, _: &Version, _: Option<Replacement<'_>>) -> Result<Item> {
        unreachable!()
    }
    fn remove_file(&self, _: &str, _: &Version) -> Result<()> {
        unreachable!()
    }
}

#[test]
fn reconnect_uploads_latest_save_and_preserves_competing_edit() -> Result<()> {
    for conflict in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir(&root)?;
        fs::write(root.join("file"), b"original")?;
        fs::write(root.join("pinned"), b"available")?;
        let (probe, started) = mpsc::channel();
        let (resume, go) = mpsc::channel();
        let attempts = Arc::new(AtomicU64::default());
        let drive = Intermittent {
            local: Local(root.clone()),
            online: Default::default(),
            probe,
            resume: Mutex::new(go),
            attempts: attempts.clone(),
        };
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.pin(&drive, "/pinned")?;
        let mount = Mount::new(Box::new(drive), cache, true, Duration::from_millis(1))?
            .with_write_back()?;
        let uploads = mount.uploads.as_ref().unwrap();
        let node = mount.index.lock().register("/file".into());
        let save = |bytes: &[u8]| -> Result<()> {
            let h = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), false)?;
            mount.modify(
                &node,
                node.live.lock().as_mut().unwrap(),
                false,
                Some(bytes.len() as u64),
                |f| f.write_all_at(bytes, 0),
            )?;
            mount.finish(&node, h, true)
        };
        save(b"first")?;
        uploads.wait_for_folder("/file");
        started.recv_timeout(Duration::from_secs(6))?;
        assert!(mount.reconnect_reporter()());
        assert_eq!(mount.cache.pending()?[0].state, "queued");
        *mount.parent(&node).listing.lock() = None;
        let pinned = mount.index.lock().register("/pinned".into());
        let reader = mount.begin(&pinned, OpenFlags(libc::O_RDONLY), false)?;
        assert!(matches!(
            &*mount.parent(&node).listing.lock(),
            Some((None, _))
        ));
        assert!(mount.item(&pinned, true)?.is_some());
        assert!(matches!(
            &pinned.live.lock().as_ref().unwrap().contents,
            Contents::Complete(_)
        ));
        mount.finish(&pinned, reader, true)?;
        save(b"latest bytes")?;
        assert_eq!(
            mount
                .mutation_item(&node, true)
                .unwrap_err()
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error),
            Some(libc::ENETDOWN)
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert_eq!(fs::read(root.join("file"))?, b"original");
        if conflict {
            fs::write(root.join("file"), b"another writer")?;
        }
        resume.send(())?;
        // Shutdown drains an online queue; ensure recovery happens before it.
        uploads.wait_for_reconnect();
        uploads.wait_for_folder("/file");
        assert!(!mount.reconnect_reporter()());
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        if conflict {
            assert_eq!(fs::read(root.join("file"))?, b"another writer");
            let pending = mount.cache.pending()?;
            assert_eq!(pending[0].state, "conflict");
            assert_eq!(
                fs::read(mount.cache.blobs.join(&pending[0].blob))?,
                b"latest bytes"
            );
        } else {
            assert!(mount.cache.pending()?.is_empty());
            assert_eq!(fs::read(root.join("file"))?, b"latest bytes");
        }
    }
    Ok(())
}
