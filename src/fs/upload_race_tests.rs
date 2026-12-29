use super::*;
use crate::drive::Version;
use std::{fs, path::Path, sync::mpsc, thread};

const TIMEOUT: Duration = Duration::from_secs(10);

struct PausedUpload {
    local: Local,
    after_commit: bool,
    paused: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
}

impl Drive for PausedUpload {
    fn identity(&self) -> String {
        self.local.identity()
    }
    fn list(&self, path: &str) -> Result<Listing> {
        self.local.list(path)
    }
    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        let pause = || -> Result<()> {
            self.paused.send(())?;
            self.resume.lock().recv_timeout(TIMEOUT)?;
            Ok(())
        };
        if !self.after_commit {
            pause()?;
        }
        let item = self.local.upload(path, version, source)?;
        if self.after_commit {
            pause()?;
        }
        Ok(item)
    }
    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()> {
        self.local.download(path, version, dest)
    }
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        self.local.read_range(path, item, offset, dest)
    }
    fn mkdir(&self, path: &str) -> Result<()> {
        self.local.mkdir(path)
    }
    fn rename(
        &self,
        from: &str,
        to: &str,
        version: &Version,
        replace: Option<Replacement<'_>>,
    ) -> Result<Item> {
        self.local.rename(from, to, version, replace)
    }
    fn remove_file(&self, path: &str, version: &Version) -> Result<()> {
        self.local.remove_file(path, version)
    }
}

fn race_first_upload(destination: Option<&str>, after_commit: bool) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    let state = tmp.path().join("state");
    fs::create_dir(&root)?;
    let (paused, reached) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let drive = PausedUpload {
        local: Local(root.clone()),
        after_commit,
        paused,
        resume: Mutex::new(go),
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&state, 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let parent = INodeNo(1);
    let name = OsStr::new("note");
    let node = mount.child(parent, name)?;
    let writer = mount.begin(&node, OpenFlags(libc::O_RDWR), true)?;
    {
        let mut guard = node.live.lock();
        mount.modify(&node, guard.as_mut().unwrap(), false, Some(5), |file| {
            file.write_all_at(b"saved", 0)
        })?;
    }
    mount.finish(&node, writer, true)?;
    mount.uploads.as_ref().unwrap().rescheduler()("/note");
    reached.recv_timeout(TIMEOUT)?;
    assert_eq!(root.join("note").try_exists()?, after_commit);

    // The worker holds the inode through publication. Wait for change_name
    // to take the namespace exclusively before allowing the worker to finish.
    let namespace = mount.namespace.clone();
    let release = thread::spawn(move || -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        while !namespace.is_locked_exclusive() {
            ensure!(
                Instant::now() < deadline,
                "mutation never entered namespace"
            );
            thread::park_timeout(Duration::from_millis(1));
        }
        resume.send(())?;
        Ok(())
    });
    let source = destination.map(|_| (parent, name, RenameFlags::empty()));
    let result = mount.change_name(source, parent, destination.map(OsStr::new).unwrap_or(name));
    release.join().unwrap()?;
    result?;
    let old = mount.child(parent, name)?;
    assert!(mount.lookup_item(&old)?.is_none());
    if let Some(to) = destination {
        let renamed = mount.child(parent, OsStr::new(to))?;
        assert_eq!(renamed.ino, node.ino);
        assert_eq!(mount.lookup_item(&renamed)?.unwrap().size, 5);
    }
    drop(mount);

    // Shutdown drains queued deletes. Reopen the journal to catch stale work
    // that could recreate the original name on a later sync.
    let cache = Cache::open(&state, 0)?;
    cache.bind(&Local(root.clone()))?;
    assert!(cache.pending()?.is_empty());
    assert!(cache.pending_deletes()?.is_empty());
    assert!(!root.join("note").try_exists()?);
    assert_eq!(
        fs::read_dir(&root)?.count(),
        usize::from(destination.is_some())
    );
    if let Some(to) = destination {
        assert_eq!(fs::read(root.join(to))?, b"saved");
    }
    Ok(())
}

#[test]
fn rename_during_first_upload_preserves_bytes_only_at_destination() -> Result<()> {
    race_first_upload(Some("renamed"), false)?;
    race_first_upload(Some("renamed"), true)
}

#[test]
fn unlink_during_first_upload_leaves_no_remote_file() -> Result<()> {
    race_first_upload(None, false)?;
    race_first_upload(None, true)
}
