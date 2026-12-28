use super::*;
use crate::drive::Version;
use std::{fs, path::Path, sync::mpsc, thread};

const TIMEOUT: Duration = Duration::from_secs(10);

struct PausedDelete {
    reclaim: bool,
    local: Local,
    paused: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
}

impl Drive for PausedDelete {
    fn identity(&self) -> String {
        self.local.identity()
    }
    fn list(&self, path: &str) -> Result<Listing> {
        self.local.list(path)
    }
    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        self.local.upload(path, version, source)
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
        self.paused.send(())?;
        self.resume.lock().recv_timeout(TIMEOUT)?;
        self.local.remove_file(path, version)?;
        if self.reclaim {
            fs::write(self.local.0.join(split(path).1), b"another editor")?;
        }
        Ok(())
    }
}

#[test]
fn office_lock_create_waits_for_delete_and_rechecks_ownership() -> Result<()> {
    for (changed, reclaim, late) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, true, true),
        (false, false, true),
    ] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir(&root)?;
        let name = ".~lock.new.xlsx#";
        let remote = root.join(name);
        fs::write(&remote, b"original")?;
        let (paused, reached) = mpsc::channel();
        let (resume, go) = mpsc::channel();
        let drive = PausedDelete {
            reclaim,
            local: Local(root),
            paused,
            resume: Mutex::new(go),
        };
        let mount = Mount::new(
            Box::new(drive),
            Cache::open(&tmp.path().join("state"), 0)?,
            true,
            Duration::from_secs(60),
        )?
        .with_write_back()?;
        let parent = INodeNo(1);
        let node = mount.child(parent, OsStr::new(name))?;
        assert!(mount.lookup_item(&node)?.is_some());
        mount.change_name(None, parent, OsStr::new(name))?;
        mount.uploads.as_ref().unwrap().rescheduler()(&node.path);
        reached.recv_timeout(TIMEOUT)?;
        if changed {
            fs::write(&remote, b"another editor")?;
        }
        let result = thread::scope(|scope| -> Result<_> {
            if late {
                // Start only after publication, bypassing CREATE's wait path.
                resume.send(())?;
                mount
                    .uploads
                    .as_ref()
                    .unwrap()
                    .wait_for_publication(&node.path);
                assert!(!mount.cache.deleting(&node.path)?);
                return Ok(mount.create_file(
                    parent,
                    OsStr::new(name),
                    OpenFlags(libc::O_RDWR | libc::O_EXCL),
                ));
            }
            let (done, result) = mpsc::channel();
            let mount = &mount;
            scope.spawn(move || {
                let created = mount.create_file(
                    parent,
                    OsStr::new(name),
                    OpenFlags(libc::O_RDWR | libc::O_EXCL),
                );
                done.send(created).unwrap();
            });
            let early = result.recv_timeout(Duration::from_millis(100));
            resume.send(())?;
            assert!(
                matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
                "{early:?}"
            );
            Ok(result.recv_timeout(TIMEOUT)?)
        })?;
        if changed || reclaim {
            assert_eq!(errno(result.unwrap_err()), Errno::EEXIST);
            let current = mount.child(parent, OsStr::new(name))?;
            assert!(mount.lookup_item(&current)?.is_some());
            let retry = mount.create_file(
                parent,
                OsStr::new(name),
                OpenFlags(libc::O_RDWR | libc::O_EXCL),
            );
            assert_eq!(errno(retry.unwrap_err()), Errno::EEXIST);
            assert_eq!(fs::read(&remote)?, b"another editor");
        } else {
            let (attr, writer) = result?;
            let new = mount.child(parent, OsStr::new(name))?;
            assert_eq!(attr.ino, new.ino);
            mount.finish(&new, writer, true)?;
            drop(mount);
            assert_eq!(fs::read(&remote)?, b"");
        }
    }
    Ok(())
}
