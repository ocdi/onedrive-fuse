use super::*;
use crate::drive::Version;
use std::{fs, path::Path, sync::mpsc, thread};

const TIMEOUT: Duration = Duration::from_secs(10);

#[path = "../../tests/support/onlyoffice.rs"]
mod fixture;
fn docx(text: &str) -> Result<Vec<u8>> {
    fixture::package("word/document.xml", text, "ONLYOFFICE/10")
}

#[test]
fn onlyoffice_rejects_understated_directory_count() -> Result<()> {
    let mut data = docx("test")?;
    let image = data
        .windows(13)
        .position(|w| w == b"image payload")
        .unwrap();
    data[image] ^= 1;
    let footer = data.len() - 22;
    data[footer + 8..footer + 12].copy_from_slice(&[4, 0, 4, 0]);
    let file = tempfile::tempfile()?;
    file.write_all_at(&data, 0)?;
    assert!(onlyoffice::complete(&file, data.len() as u64, "word/document.xml").is_err());
    Ok(())
}

#[test]
fn onlyoffice_rejects_overflowing_zip64_member_in_classic_archive() -> Result<()> {
    let mut data = docx("test")?;
    // Add a ZIP64 compressed size to the first central directory record.
    let dir = data.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    let name = u16::from_le_bytes(data[dir + 28..dir + 30].try_into()?);
    let extra = dir + 46 + usize::from(name);
    assert_eq!(&data[dir + 30..dir + 32], &[0, 0]);
    data[dir + 20..dir + 24].copy_from_slice(&u32::MAX.to_le_bytes());
    data[dir + 30..dir + 32].copy_from_slice(&12u16.to_le_bytes());
    data.splice(
        extra..extra,
        [1, 0, 8, 0].into_iter().chain(u64::MAX.to_le_bytes()),
    );
    let end = data.len() - 22;
    data[end + 12..end + 16].copy_from_slice(&u32::try_from(end - dir)?.to_le_bytes());
    let file = tempfile::tempfile()?;
    file.write_all_at(&data, 0)?;
    assert!(onlyoffice::complete(&file, data.len() as u64, "word/document.xml").is_err());
    Ok(())
}

#[test]
fn onlyoffice_requires_a_complete_rewrite_and_preserves_conflicts() -> Result<()> {
    for (name, part) in [
        ("test.docx", "word/document.xml"),
        ("test.XLSX", "xl/workbook.xml"),
        ("test.pptx", "ppt/presentation.xml"),
    ] {
        check_rewrite(name, part)?;
    }
    Ok(())
}

fn check_rewrite(name: &str, part: &str) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    let state = tmp.path().join("state");
    fs::create_dir(&root)?;
    let remote = root.join(name);
    let path = format!("/{name}");
    let path = path.as_str();
    let package = |text| fixture::package(part, text, "ONLYOFFICE/10");
    let old = package("original document")?;
    fs::write(&remote, &old)?;
    let mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&state, 0)?,
        true,
        Duration::ZERO,
    )?
    .with_write_back()?;
    let node = mount.index.lock().register(path.into());
    let writer = mount.begin(&node, OpenFlags(libc::O_RDWR), false)?;
    let uploads = mount.uploads.as_ref().unwrap();
    let save = |data: &[u8]| -> Result<()> {
        mount.write_at(&node, 0, data)?;
        mount.resize(&node, Some(writer), data.len() as u64, None)
    };
    let edit = package("edited")?;
    save(&edit)?; // No lock.
    assert_eq!(mount.cache.pending()?[0].state, "editing");
    uploads.office_changed(&format!("/.~lock.{name}#"), OfficeLock::Created);
    // Rewriting just a prefix leaves a valid old archive on disk.
    mount.write_at(&node, 0, &edit[..10])?;
    mount.resize(&node, Some(writer), edit.len() as u64, None)?;
    assert_eq!(uploads.sync_now()(), 0);
    let wrong_part = if part == "xl/workbook.xml" {
        "ppt/presentation.xml"
    } else {
        "xl/workbook.xml"
    };
    save(&fixture::package(wrong_part, "edited", "ONLYOFFICE/10")?)?;
    assert_eq!(mount.cache.pending()?[0].state, "editing");
    let other = fixture::package(part, "other editor", "OtherEditor/1")?;
    save(&other)?;
    assert_eq!(uploads.sync_now()(), 0);
    assert_eq!(mount.cache.pending()?[0].state, "editing");
    mount.finish(&node, writer, false)?;
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(&remote)?, other);
    // A readable prefix and a damaged entry are insufficient.
    save(&edit[..edit.len() - 1])?;
    assert_eq!(uploads.sync_now()(), 0);
    let mut corrupt = edit.clone();
    let i = corrupt.windows(6).position(|w| w == b"edited").unwrap();
    corrupt[i] ^= 1;
    save(&corrupt)?;
    assert_eq!(uploads.sync_now()(), 0);
    assert_eq!(fs::read(&remote)?, other);
    save(&edit)?;
    // An unfinished replacement must leave the acknowledged revision intact,
    // even when Sync Now forces its timer to run.
    mount.write_at(&node, 0, b"partial")?;
    assert_eq!(uploads.sync_now()(), 1);
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(&remote)?, other);
    let queued = mount.cache.queued(path)?.unwrap();
    assert_eq!(fs::read(mount.cache.blobs.join(queued.blob))?, edit);
    save(&edit)?;
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(&remote)?, edit);
    let newer = package("retained after conflict")?;
    fs::write(&remote, b"other device")?;
    save(&newer)?;
    uploads.wait_for_folder(path);
    assert!(mount.finish(&node, writer, true).is_err());
    drop(mount);
    let cache = Cache::open(&state, 0)?;
    let pending = cache.pending()?;
    assert_eq!(pending[0].state, "conflict");
    assert_eq!(fs::read(cache.blobs.join(&pending[0].blob))?, newer);
    assert_eq!(fs::read(remote)?, b"other device");
    Ok(())
}

#[test]
fn onlyoffice_edit_during_first_upload_uses_published_version() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    let (paused, reached) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let drive = FaultDrive {
        local: Local(root.clone()),
        fault: Fault::PauseUpload {
            after_commit: false,
            paused,
            resume: Mutex::new(go),
        },
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::ZERO,
    )?
    .with_write_back()?;
    let path = "/new.docx";
    let node = mount.index.lock().register(path.into());
    let writer = mount.begin(&node, OpenFlags(libc::O_RDWR), true)?;
    let uploads = mount.uploads.as_ref().unwrap();
    uploads.office_changed("/.~lock.new.docx#", OfficeLock::Created);
    let first = docx("first")?;
    let second = docx("second")?;
    mount.write_at(&node, 0, &first[..25])?;
    mount.write_at(&node, 25, &first[25..])?;
    assert_eq!(uploads.sync_now()(), 0);
    mount.resize(&node, Some(writer), first.len() as u64, None)?;
    assert_eq!(uploads.sync_now()(), 1);
    reached.recv_timeout(TIMEOUT)?;
    // The edit starts while the first revision is still being sent, but
    // its save completes only after the first reply updates the base.
    mount.write_at(&node, 0, &second)?;
    resume.send(())?;
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(root.join("new.docx"))?, first);
    mount.resize(&node, Some(writer), second.len() as u64, None)?;
    assert_eq!(uploads.sync_now()(), 1);
    reached.recv_timeout(TIMEOUT)?;
    resume.send(())?;
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(root.join("new.docx"))?, second);
    mount.finish(&node, writer, true)?;
    assert!(mount.cache.pending()?.is_empty());
    Ok(())
}

struct FaultDrive {
    local: Local,
    fault: Fault,
}

enum Fault {
    AppliedTime {
        applied: mpsc::Sender<()>,
        stale: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    },
    PauseTimestamp {
        paused: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    },
    DelayedListing {
        uploading: mpsc::Sender<()>,
        commit: Mutex<Option<mpsc::Receiver<()>>>,
        captured: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    },
    PauseUpload {
        after_commit: bool,
        paused: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    },
    RejectRename,
    LoseRenameReply,
}

impl Drive for FaultDrive {
    fn identity(&self) -> String {
        self.local.identity()
    }
    fn list(&self, path: &str) -> Result<Listing> {
        self.local.list(path)
    }
    fn prefetch_listing(
        &self,
        path: &str,
        folder: Option<&str>,
        allow: &dyn Fn() -> bool,
    ) -> Result<(Listing, crate::drive::Shortcuts)> {
        let page = self.local.prefetch_listing(path, folder, allow)?;
        if let Fault::DelayedListing {
            captured, resume, ..
        } = &self.fault
        {
            captured.send(())?;
            resume.lock().recv_timeout(TIMEOUT)?;
        }
        Ok(page)
    }
    fn set_modified(&self, path: &str, version: &Version, time: SystemTime) -> Result<Item> {
        if let Fault::AppliedTime {
            applied, resume, ..
        } = &self.fault
        {
            let saved = self.local.set_modified(path, version, time)?;
            applied.send(())?;
            resume.lock().recv_timeout(TIMEOUT)?;
            return Ok(saved);
        }
        let Fault::PauseTimestamp { paused, resume } = &self.fault else {
            return Err(error(libc::EOPNOTSUPP));
        };
        paused.send(())?;
        resume.lock().recv_timeout(TIMEOUT)?;
        self.local.set_modified(path, version, time)
    }
    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        if let Fault::DelayedListing {
            uploading, commit, ..
        } = &self.fault
        {
            if let Some(go) = commit.lock().take() {
                uploading.send(())?;
                go.recv_timeout(TIMEOUT)?;
            }
            return self.local.upload(path, version, source);
        }
        let Fault::PauseUpload {
            after_commit,
            paused,
            resume,
        } = &self.fault
        else {
            panic!("unexpected upload during rename");
        };
        let pause = || -> Result<()> {
            paused.send(())?;
            resume.lock().recv_timeout(TIMEOUT)?;
            Ok(())
        };
        if !after_commit {
            pause()?;
        }
        let item = self.local.upload(path, version, source)?;
        if *after_commit {
            pause()?;
        }
        Ok(item)
    }
    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()> {
        self.local.download(path, version, dest)
    }
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        self.local
            .read_range(path, item, offset, dest)
            .inspect_err(|err| {
                if let Fault::AppliedTime { stale, .. } = &self.fault {
                    assert_eq!(
                        err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
                        Some(libc::ESTALE)
                    );
                    stale.send(()).unwrap();
                }
            })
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
        if matches!(self.fault, Fault::RejectRename) {
            return Err(error(libc::EINVAL));
        }
        let moved = self.local.rename(from, to, version, replace)?;
        if matches!(self.fault, Fault::LoseRenameReply) {
            return Err(error(libc::ETIMEDOUT));
        }
        Ok(moved)
    }
    fn remove_file(&self, path: &str, version: &Version) -> Result<()> {
        self.local.remove_file(path, version)
    }
}

#[test]
fn publishing_a_saved_file_protects_an_open_reader_until_last_close() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    let (paused, reached) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let drive = FaultDrive {
        local: Local(root),
        fault: Fault::PauseUpload {
            after_commit: false,
            paused,
            resume: Mutex::new(go),
        },
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let node = mount.child(INodeNo(1), OsStr::new("note"))?;
    let writer = mount.begin(&node, OpenFlags(libc::O_RDWR), true)?;
    mount.write_at(&node, 0, b"saved")?;
    mount.finish(&node, writer, true)?;
    let uploads = mount.uploads.as_ref().unwrap();
    uploads.rescheduler()("/note");
    reached.recv_timeout(TIMEOUT)?;
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    resume.send(())?;
    uploads.wait_for_folder("/note");
    mount.cache.evict()?;
    let (_, blob) = mount.cache.pinned("/note")?;
    assert_eq!(fs::read(&blob)?, b"saved");
    mount.finish(&node, reader, true)?;
    assert!(!blob.try_exists()?);
    Ok(())
}

fn race_first_upload(destination: Option<&str>, after_commit: bool) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    let state = tmp.path().join("state");
    fs::create_dir(&root)?;
    let (paused, reached) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let drive = FaultDrive {
        local: Local(root.clone()),
        fault: Fault::PauseUpload {
            after_commit,
            paused,
            resume: Mutex::new(go),
        },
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

    // Git must be able to stat, open, read and close the saved bytes
    // even before the backend has created the remote file.
    assert!(node.live.try_lock().is_some());
    assert_eq!(mount.attr(&node)?.size, 5);
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    let mut buf = [0; 5];
    assert_eq!(reads::read_prefix(&mount, node.ino, &mut buf)?, 5);
    assert_eq!(&buf, b"saved");
    mount.finish(&node, reader, true)?;

    // Hold the index until change_name has taken the namespace. It must
    // release the namespace before waiting for the paused upload.
    let source = destination.map(|_| (parent, name, RenameFlags::empty()));
    thread::scope(|scope| -> Result<()> {
        let index = mount.index.lock();
        let change = scope.spawn(|| {
            mount.change_name(source, parent, destination.map(OsStr::new).unwrap_or(name))
        });
        let deadline = Instant::now() + TIMEOUT;
        while !mount.namespace.is_locked_exclusive() {
            ensure!(
                Instant::now() < deadline,
                "mutation never entered namespace"
            );
            thread::yield_now();
        }
        drop(index);
        {
            let _names = mount
                .namespace
                .try_read_for(Duration::from_secs(2))
                .context("upload stalled unrelated lookups")?;
            let sibling = mount.child(parent, OsStr::new("other"))?;
            assert!(mount.lookup_item(&sibling)?.is_none());
            assert!(!change.is_finished());
        }
        resume.send(())?;
        change.join().unwrap()
    })?;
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

#[test]
fn waiting_rename_rejects_a_replaced_destination() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("source"), b"original")?;
    fs::write(root.join("other"), b"replacement")?;
    let mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?;
    let parent = INodeNo(1);
    let source = mount.child(parent, OsStr::new("source"))?;
    let rename = |name: &str| {
        mount.change_name(
            Some((parent, OsStr::new(name), RenameFlags::empty())),
            parent,
            OsStr::new("target"),
        )
    };
    thread::scope(|scope| -> Result<()> {
        let writer = source.writer.lock();
        let index = mount.index.lock();
        let change = scope.spawn(|| rename("source"));
        let deadline = Instant::now() + TIMEOUT;
        while !mount.namespace.is_locked_exclusive() {
            ensure!(Instant::now() < deadline, "rename never entered namespace");
            thread::yield_now();
        }
        drop(index);
        drop(
            mount
                .namespace
                .try_read_for(Duration::from_secs(2))
                .context("rename kept namespace while waiting")?,
        );
        rename("other")?;
        drop(writer);
        assert_eq!(errno(change.join().unwrap().unwrap_err()), Errno::ESTALE);
        Ok(())
    })?;
    assert_eq!(fs::read(root.join("source"))?, b"original");
    assert_eq!(fs::read(root.join("target"))?, b"replacement");
    Ok(())
}

#[test]
fn replacement_rollback_and_source_conflict_preserve_both_copies() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("index.lock"), b"saved")?;
    fs::write(root.join("index"), b"original")?;
    let mut mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&tmp.path().join("state"), 1024)?,
        true,
        Duration::from_secs(60),
    )?;
    // Dispatch manually so neither the rollback nor the conflict is timed.
    mount.uploads = Some(Arc::default());
    let parent = INodeNo(1);
    let src = mount.child(parent, OsStr::new("index.lock"))?;
    let dst = mount.child(parent, OsStr::new("index"))?;
    let source = mount.lookup_item(&src)?.unwrap();
    let target = mount.lookup_item(&dst)?.unwrap();
    let cache = &mount.cache;
    cache.acquire(&*mount.drive, &dst.path, Some(&target), false, false)?;
    cache.release(&dst.path)?;
    let rename = |flags| {
        mount.change_name(
            Some((parent, OsStr::new("index.lock"), flags)),
            parent,
            OsStr::new("index"),
        )
    };
    assert_eq!(
        errno(rename(RenameFlags::RENAME_NOREPLACE).unwrap_err()),
        Errno::EEXIST
    );
    cache.db.lock().execute_batch(
        "CREATE TEMP TRIGGER reject_move BEFORE INSERT ON pending_moves
         BEGIN SELECT RAISE(ABORT, 'interrupted replacement'); END;",
    )?;
    assert!(rename(RenameFlags::empty()).is_err());
    cache.db.lock().execute_batch("DROP TRIGGER reject_move")?;
    assert!(cache.pending_moves()?.is_empty());
    assert_eq!(mount.lookup_item(&src)?.unwrap(), source);
    let old = cache.cached(&dst.path, Some(&target), false)?.unwrap();
    assert_eq!(io::read_to_string(old)?, "original");
    cache.release(&dst.path)?;

    rename(RenameFlags::empty())?;
    assert!(cache.pinned(&dst.path).is_err());
    assert_eq!(cache.clear_clean()?, 0);
    fs::write(root.join("index.lock"), b"another device")?;
    assert!(cache.sync_move(&*mount.drive, &dst.path).is_err());
    assert_eq!(cache.pending_moves()?[0].state, "conflict");
    assert_eq!(fs::read(root.join("index"))?, b"original");
    assert_eq!(fs::read(root.join("index.lock"))?, b"another device");
    let copy = cache.cached(&dst.path, Some(&source), false)?.unwrap();
    assert_eq!(io::read_to_string(copy)?, "saved");
    Ok(())
}

#[test]
fn rename_error_refreshes_both_parents_before_retry() -> Result<()> {
    for fault in [Fault::RejectRename, Fault::LoseRenameReply] {
        let committed = matches!(fault, Fault::LoseRenameReply);
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir_all(root.join("folder"))?;
        fs::write(root.join("note"), b"saved")?;
        let drive = FaultDrive {
            local: Local(root.clone()),
            fault,
        };
        let mount = Mount::new(
            Box::new(drive),
            Cache::open(&tmp.path().join("state"), 0)?,
            true,
            Duration::from_secs(60),
        )?;
        let parent = INodeNo(1);
        let name = OsStr::new("note");
        let folder = mount.child(parent, OsStr::new("folder"))?;
        let src = mount.child(parent, name)?;
        let dst = mount.child(folder.ino, name)?;
        assert!(mount.lookup_item(&src)?.is_some());
        assert!(mount.lookup_item(&dst)?.is_none());
        let rename =
            || mount.change_name(Some((parent, name, RenameFlags::empty())), folder.ino, name);
        let expected = if committed {
            Errno::ETIMEDOUT
        } else {
            Errno::EINVAL
        };
        assert_eq!(errno(rename().unwrap_err()), expected);
        assert_eq!(mount.lookup_item(&src)?.is_some(), !committed);
        assert_eq!(mount.lookup_item(&dst)?.is_some(), committed);
        if committed {
            let target = root.join("folder/note");
            assert_eq!(fs::read(&target)?, b"saved");
            fs::write(&target, b"another editor")?;
            assert_eq!(errno(rename().unwrap_err()), Errno::ENOENT);
            assert_eq!(fs::read(target)?, b"another editor");
            assert!(!root.join("note").exists());
        } else {
            assert_eq!(fs::read(root.join("note"))?, b"saved");
            assert!(!root.join("folder/note").exists());
        }
    }
    Ok(())
}

#[test]
fn empty_file_renamed_before_dispatch_uploads_only_the_new_name() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    let mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let file = mount
        .cache
        .acquire(&*mount.drive, "/new", None, true, true)?;
    mount.cache.enqueue("/new", &file, None)?;
    mount.cache.release("/new")?;
    let parent = INodeNo(1);
    mount.change_name(
        Some((parent, OsStr::new("new"), RenameFlags::empty())),
        parent,
        OsStr::new("note"),
    )?;
    assert!(mount.cache.queued("/new")?.is_none());
    drop(mount);
    assert_eq!(fs::read(root.join("note"))?, b"");
    assert!(!root.join("new").exists());
    Ok(())
}

#[test]
fn queued_child_blocks_parent_rename_until_cancelled() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    let state = tmp.path().join("state");
    fs::create_dir_all(root.join("before"))?;
    let mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&state, 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let parent = INodeNo(1);
    let name = OsStr::new("before");
    let folder = mount.child(parent, name)?;
    assert!(mount.lookup_item(&folder)?.unwrap().folder);
    // Journal the child without scheduling a worker, so dispatch cannot win.
    let path = "/before/note";
    let file = mount.cache.acquire(&*mount.drive, path, None, true, true)?;
    file.write_all_at(b"saved", 0)?;
    mount.cache.enqueue(path, &file, None)?;
    mount.cache.release(path)?;
    let rename = || {
        mount.change_name(
            Some((parent, name, RenameFlags::empty())),
            parent,
            OsStr::new("after"),
        )
    };
    assert_eq!(errno(rename().unwrap_err()), Errno::EBUSY);
    let queued = mount.cache.queued(path)?.unwrap();
    assert_eq!(fs::read(mount.cache.blobs.join(queued.blob))?, b"saved");
    assert!(!root.join("after").exists());
    mount.change_name(None, folder.ino, OsStr::new("note"))?;
    rename()?;
    drop(mount);
    let cache = Cache::open(&state, 0)?;
    cache.bind(&Local(root.clone()))?;
    assert!(cache.pending()?.is_empty());
    assert!(cache.pending_deletes()?.is_empty());
    assert!(!root.join("before").exists());
    assert_eq!(fs::read_dir(root.join("after"))?.count(), 0);
    Ok(())
}

// Exercise the same open, write, fsync and rename paths as a kernel mount.
// The Graph crash fixture kills the process while these handles are still open.
impl Mount {
    fn exercise_editor_save(&self, bytes: &[u8], replace: bool) -> Result<()> {
        let parent = INodeNo(1);
        let name = OsStr::new("file");
        let target = self.child(parent, name)?;
        let _reader = self.begin(&target, OpenFlags(libc::O_RDONLY), false)?;
        let temp = OsStr::new(".save.tmp");
        let node = if replace {
            self.child(parent, temp)?
        } else {
            target
        };
        let writer = self.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), replace)?;
        self.write_at(&node, 0, bytes)?;
        // Synchronous fsync blocks in the upload. Offline write-back first
        // acknowledges both the local save and the editor's replacement.
        self.finish(&node, writer, false)?;
        if replace {
            self.change_name(Some((parent, temp, RenameFlags::empty())), parent, name)?;
            assert!(self.cache.queued("/file")?.is_some());
        }
        Ok(())
    }

    pub(crate) fn exercise_editor_upload(&self, bytes: &[u8], online: &dyn Drive) -> Result<()> {
        let replace = self.uploads.is_some();
        self.exercise_editor_save(bytes, replace)?;
        if replace {
            crate::writeback::with_queue_retry(|| self.cache.upload(online, "/file"))?;
        }
        bail!("upload returned before simulated crash")
    }
}

impl Mount {
    pub(crate) fn queue_disconnected_save(&self, bytes: &[u8], replace: bool) -> Result<()> {
        self.drive.connectivity().unwrap().manager(Some(false));
        self.exercise_editor_save(bytes, replace)?;
        // Make the existing timer due while disconnected. This cannot
        // schedule a missing job or wait for an offline worker.
        self.uploads.as_ref().unwrap().wait_for_folder("/file");
        Ok(())
    }

    pub(crate) fn wait_for_editor_save(&self) {
        let uploads = self.uploads.as_ref().unwrap();
        uploads.wait_for_reconnect();
        uploads.wait_for_folder("/file");
        assert!(!self.reconnecting());
    }

    pub(crate) fn recover_saved_files(&self, path: &str) -> Result<()> {
        let uploads = self.uploads.as_ref().unwrap();
        self.schedule_saved_files(uploads)?;
        uploads.wait_for_folder(path);
        Ok(())
    }
}

#[test]
fn delayed_listing_cannot_roll_back_append_offset() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    fs::create_dir(&remote)?;
    fs::write(remote.join("note"), b"old")?;
    let (uploading, started) = mpsc::channel();
    let (commit, proceed) = mpsc::channel();
    let (captured, ready) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let mount = Mount::new(
        Box::new(FaultDrive {
            local: Local(remote.clone()),
            fault: Fault::DelayedListing {
                uploading,
                commit: Mutex::new(Some(proceed)),
                captured,
                resume: Mutex::new(go),
            },
        }),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let root = mount.node(INodeNo(1))?;
    let node = mount.child(root.ino, OsStr::new("note"))?;
    assert_eq!(mount.attr(&node)?.size, 3);
    let uploads = mount.uploads.as_ref().unwrap();
    let append = |bytes: &[u8]| -> Result<()> {
        let writer = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_APPEND), false)?;
        // FUSE receives an offset from the kernel for append writes.
        let end = mount.attr(&node)?.size;
        mount.write_at(&node, end, bytes)?;
        mount.finish(&node, writer, true)?;
        uploads.rescheduler()(&node.path);
        Ok(())
    };
    append(b"-first")?;
    started.recv_timeout(TIMEOUT)?;
    let actions = actions::Actions::new(&mount);
    let generation = root.invalidations.load(Ordering::Relaxed);
    thread::scope(|scope| -> Result<()> {
        let refresh = scope.spawn(|| {
            actions.fetch(
                "/",
                Instant::now(),
                &Default::default(),
                actions::Fetch::Background(&root, generation),
            )
        });
        ready.recv_timeout(TIMEOUT)?;
        commit.send(())?;
        uploads.wait_for_folder(&node.path);
        assert!(mount.cache.pending()?.is_empty());
        assert_eq!(fs::read(remote.join("note"))?, b"old-first");
        resume.send(())?;
        assert!(refresh.join().unwrap().is_err());
        Ok(())
    })?;
    let current = Local::item(&remote.join("note"))?;
    for item in [
        mount.lookup_item(&node)?.unwrap(),
        mount.cache.browse_snapshot("/")?.unwrap().items["note"].clone(),
    ] {
        assert_eq!(item.version, current.version);
        assert_eq!(item.size, 9);
    }
    append(b"-second")?;
    uploads.wait_for_folder(&node.path);
    assert!(mount.cache.pending()?.is_empty());
    assert_eq!(fs::read(remote.join("note"))?, b"old-first-second");
    Ok(())
}

#[test]
fn open_handles_follow_rename_across_listing_expiry() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    fs::create_dir_all(remote.join("folder"))?;
    fs::write(remote.join("folder/note"), b"original")?;
    let mount = Mount::new(
        Box::new(Local(remote.clone())),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?;
    let root = mount.node(INodeNo(1))?;
    let folder = mount.child(root.ino, OsStr::new("folder"))?;
    assert!(mount.lookup_item(&folder)?.unwrap().folder);
    let node = mount.child(folder.ino, OsStr::new("note"))?;
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    let writer = mount.begin(&node, OpenFlags(libc::O_RDWR), false)?;
    let rename_folder = || {
        mount.change_name(
            Some((root.ino, OsStr::new("folder"), RenameFlags::empty())),
            root.ino,
            OsStr::new("moved"),
        )
    };
    for (dir, path) in [(&root, "marker"), (&folder, "folder/marker")] {
        fs::write(remote.join(path), b"new")?;
        dir.listing.lock().as_mut().unwrap().0 = Some(Instant::now() - mount.ttl);
        assert!(mount.with_listing(dir, false, |items| items.contains_key("marker"))?);
    }
    assert_eq!(errno(rename_folder().unwrap_err()), Errno::EBUSY);
    mount.change_name(
        Some((folder.ino, OsStr::new("note"), RenameFlags::empty())),
        folder.ino,
        OsStr::new("new"),
    )?;
    let moved = mount.node(node.ino)?;
    assert_eq!(moved.path, "/folder/new");
    assert_eq!(mount.child(folder.ino, OsStr::new("new"))?.ino, node.ino);
    mount.write_at(&moved, 8, b"-edit")?;
    assert_eq!(mount.attr(&moved)?.size, 13);
    let mut buf = [0; 13];
    assert_eq!(reads::read_prefix(&mount, node.ino, &mut buf)?, buf.len());
    assert_eq!(&buf, b"original-edit");
    mount.finish(&moved, writer, true)?;
    mount.finish(&moved, reader, true)?;
    // Make the stale listing deterministic even on coarse timestamp filesystems.
    {
        let mut listing = root.listing.lock();
        let folder = listing.as_mut().unwrap().1.get_mut("folder").unwrap();
        folder.version.as_mut().unwrap().etag = "before-edit".into();
    }
    rename_folder()?;
    assert_eq!(mount.node(folder.ino)?.path, "/moved");
    assert_eq!(mount.node(node.ino)?.path, "/moved/new");
    assert_eq!(fs::read(remote.join("moved/new"))?, b"original-edit");
    assert!(!remote.join("moved/note").exists());
    assert!(!remote.join("folder").exists());
    Ok(())
}

#[test]
fn folder_rename_rejects_replacement_at_cached_path() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    fs::create_dir_all(remote.join("folder"))?;
    fs::write(remote.join("folder/note"), b"original")?;
    let mount = Mount::new(
        Box::new(Local(remote.clone())),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?;
    let root = INodeNo(1);
    let name = OsStr::new("folder");
    let folder = mount.child(root, name)?;
    assert!(mount.lookup_item(&folder)?.unwrap().folder);
    fs::rename(remote.join("folder"), remote.join("elsewhere"))?;
    fs::create_dir(remote.join("folder"))?;
    fs::write(remote.join("folder/note"), b"replacement")?;
    let result = mount.change_name(
        Some((root, name, RenameFlags::empty())),
        root,
        OsStr::new("moved"),
    );
    assert_eq!(errno(result.unwrap_err()), Errno::ESTALE);
    assert_eq!(mount.node(folder.ino)?.path, "/folder");
    assert!(!remote.join("moved").exists());
    assert_eq!(fs::read(remote.join("elsewhere/note"))?, b"original");
    assert_eq!(fs::read(remote.join("folder/note"))?, b"replacement");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and git"]
fn refresh_keeps_git_working_directory_attached() -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::MetadataExt;
    use std::process::{Command, Stdio};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let m = root.join("mnt");
    fs::create_dir_all(remote.join("vault"))?;
    fs::create_dir(&m)?;
    let mount = Mount::new(
        Box::new(Local(remote)),
        Cache::open(&root.join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    // Keep one shell in the vault across the parent listing refresh.
    let script = "git init -q -b initial
        echo ready
        read line
        git branch -m main
        git symbolic-ref HEAD";
    let mut shell = Command::new("sh")
        .current_dir(m.join("vault"))
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-ec", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = BufReader::new(shell.stdout.take().unwrap()).lines();
    assert_eq!(output.next().transpose()?.as_deref(), Some("ready"));
    let notify = session.notifier();
    let ino = INodeNo(m.join("vault").metadata()?.ino());
    refresh_entry(&notify, INodeNo::ROOT, "vault", ino);
    writeln!(shell.stdin.take().unwrap(), "continue")?;
    let status = shell.wait()?;
    session.umount_and_join()?;
    ensure!(status.success(), "git failed: {status}");
    assert_eq!(
        output.next().transpose()?.as_deref(),
        Some("refs/heads/main")
    );
    Ok(())
}

#[test]
fn lookup_sees_local_time_while_timestamp_request_is_blocked() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("object"), b"contents")?;
    let (paused, reached) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let drive = FaultDrive {
        local: Local(root.clone()),
        fault: Fault::PauseTimestamp {
            paused,
            resume: Mutex::new(go),
        },
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let node = mount.child(INodeNo(1), OsStr::new("object"))?;
    let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(123456);
    mount.set_modified(&node, stamp)?;
    let uploads = mount.uploads.as_ref().unwrap();
    uploads.rescheduler()("/object");
    reached.recv_timeout(TIMEOUT)?;
    assert!(node.writer.is_locked());
    assert!(node.live.try_lock().is_some());
    let attr = mount.visible_attr(&node, true)?.unwrap();
    assert_eq!(attr.mtime, stamp);
    assert_eq!(attr.size, 8);
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    assert_eq!(mount.attr(&node)?.mtime, stamp);
    resume.send(())?;
    uploads.wait_for_folder("/object");
    assert!(mount.cache.timestamp("/object")?.is_none());
    assert_eq!(mount.attr(&node)?.mtime, stamp);
    let mut bytes = [0; 8];
    assert_eq!(reads::read_prefix(&mount, node.ino, &mut bytes)?, 8);
    assert_eq!(&bytes, b"contents");
    mount.finish(&node, reader, true)?;
    assert_eq!(fs::metadata(root.join("object"))?.modified()?, stamp);
    Ok(())
}

#[test]
fn closed_replacement_does_not_wait_for_destination_upload() -> Result<()> {
    for (after_commit, conflict) in [(false, false), (true, false), (false, true)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir(&root)?;
        let target = root.join("index");
        fs::write(&target, b"original")?;
        let (paused, reached) = mpsc::channel();
        let (resume, go) = mpsc::channel();
        let drive = FaultDrive {
            local: Local(root.clone()),
            fault: Fault::PauseUpload {
                after_commit,
                paused,
                resume: Mutex::new(go),
            },
        };
        let mount = Mount::new(
            Box::new(drive),
            Cache::open(&tmp.path().join("state"), 0)?,
            true,
            Duration::from_secs(60),
        )?
        .with_write_back()?;
        let parent = INodeNo(1);
        let name = OsStr::new("index");
        let temp = OsStr::new("index.lock");
        let dst = mount.child(parent, name)?;
        let src = mount.child(parent, temp)?;
        let writer = mount.begin(&dst, OpenFlags(libc::O_RDWR | libc::O_TRUNC), false)?;
        mount.write_at(&dst, 0, b"first")?;
        mount.finish(&dst, writer, true)?;
        let uploads = mount.uploads.as_ref().unwrap();
        uploads.rescheduler()("/index");
        reached.recv_timeout(TIMEOUT)?;
        let old_reader = if after_commit {
            Some(mount.begin(&dst, OpenFlags(libc::O_RDONLY), false)?)
        } else {
            None
        };
        let writer = mount.begin(&src, OpenFlags(libc::O_RDWR), true)?;
        mount.write_at(&src, 0, b"replacement")?;
        mount.finish(&src, writer, true)?;
        let rename = || mount.change_name(Some((parent, temp, RenameFlags::empty())), parent, name);
        mount.cache.db.lock().execute_batch(
            "CREATE TEMP TRIGGER reject_swap BEFORE UPDATE OF blob ON files
            BEGIN SELECT RAISE(ABORT, 'rollback'); END;",
        )?;
        assert!(rename().is_err());
        assert_eq!(mount.cache.pending()?.len(), 2);
        mount
            .cache
            .db
            .lock()
            .execute_batch("DROP TRIGGER reject_swap")?;
        rename()?;
        let new = mount.child(parent, name)?;
        assert_eq!(new.ino, src.ino);
        assert!(new.writer.is_locked());
        assert!(
            mount
                .lookup_item(mount.child(parent, temp)?.as_ref())?
                .is_none()
        );
        let reader = mount.begin(&new, OpenFlags(libc::O_RDONLY), false)?;
        let mut bytes = [0; 11];
        assert_eq!(
            reads::read_prefix(&mount, new.ino, &mut bytes)?,
            bytes.len()
        );
        assert_eq!(&bytes, b"replacement");
        // Git can create and replace index.lock multiple times while the
        // first request still needs its original blob by name.
        for contents in [b"intermediate".as_slice(), b"latest"] {
            let retired = mount.cache.blobs.join(&mount.cache.pending()?[0].blob);
            let temp_node = mount.child(parent, temp)?;
            let writer = mount.begin(&temp_node, OpenFlags(libc::O_RDWR), true)?;
            mount.write_at(&temp_node, 0, contents)?;
            mount.finish(&temp_node, writer, true)?;
            rename()?;
            let current = mount.child(parent, name)?;
            assert_eq!(current.ino, temp_node.ino);
            assert!(current.writer.is_locked());
            let pending = mount.cache.pending()?;
            assert_eq!(pending.len(), 1);
            assert_eq!(
                fs::read(mount.cache.blobs.join(&pending[0].blob))?,
                contents
            );
            assert!(!retired.try_exists()?);
        }
        let displaced = mount.index.lock().node(new.ino)?;
        assert!(displaced.unlinked);
        bytes.fill(0);
        assert_eq!(
            reads::read_prefix(&mount, new.ino, &mut bytes)?,
            bytes.len()
        );
        assert_eq!(&bytes, b"replacement");
        mount.finish(&displaced, reader, true)?;
        if conflict {
            fs::write(&target, b"changed elsewhere")?;
        }
        resume.send(())?;
        if conflict {
            uploads.wait_for_folder("/index");
            let entries = mount.cache.pending()?;
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].state, "conflict");
            assert_eq!(
                fs::read(mount.cache.blobs.join(&entries[0].blob))?,
                b"latest"
            );
            assert_eq!(fs::read(&target)?, b"changed elsewhere");
        } else {
            reached.recv_timeout(TIMEOUT)?;
            resume.send(())?;
            uploads.wait_for_folder("/index");
            assert!(mount.cache.pending()?.is_empty());
            assert_eq!(fs::read(&target)?, b"latest");
        }
        if let Some(reader) = old_reader {
            let old = mount.index.lock().node(dst.ino)?;
            assert!(old.unlinked);
            let mut bytes = [0; 5];
            assert_eq!(reads::read_prefix(&mount, old.ino, &mut bytes)?, 5);
            assert_eq!(&bytes, b"first");
            mount.finish(&old, reader, true)?;
        }
        assert!(!root.join("index.lock").exists());
    }
    Ok(())
}

#[test]
fn writable_reopen_during_upload_preserves_each_revision() -> Result<()> {
    for (truncate, conflict) in [(false, false), (true, false), (false, true)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        let state = tmp.path().join("state");
        fs::create_dir(&root)?;
        let target = root.join("log");
        fs::write(&target, b"original")?;
        let (paused, reached) = mpsc::channel();
        let (resume, go) = mpsc::channel();
        let drive = FaultDrive {
            local: Local(root.clone()),
            fault: Fault::PauseUpload {
                after_commit: false,
                paused,
                resume: Mutex::new(go),
            },
        };
        let mount = Mount::new(
            Box::new(drive),
            Cache::open(&state, 0)?,
            true,
            Duration::from_secs(60),
        )?
        .with_write_back()?;
        let node = mount.child(INodeNo(1), OsStr::new("log"))?;
        let flags = OpenFlags(libc::O_RDWR | libc::O_TRUNC);
        let writer = mount.begin(&node, flags, false)?;
        mount.write_at(&node, 0, b"first")?;
        mount.finish(&node, writer, true)?;
        let uploads = mount.uploads.as_ref().unwrap();
        uploads.rescheduler()("/log");
        reached.recv_timeout(TIMEOUT)?;
        let old = mount.cache.blobs.join(&mount.cache.pending()?[0].blob);
        let writer = mount.begin(
            &node,
            if truncate {
                flags
            } else {
                OpenFlags(libc::O_RDWR)
            },
            false,
        )?;
        let offset = if truncate { 0 } else { 5 };
        mount.write_at(&node, offset, b"new")?;
        mount.finish(&node, writer, false)?;
        mount.write_at(&node, offset + 3, b"!")?;
        mount.finish(&node, writer, true)?;
        let expected: &[u8] = if truncate { b"new!" } else { b"firstnew!" };
        assert_eq!(fs::read(&old)?, b"first");
        let pending = mount.cache.pending()?;
        assert_eq!(pending[0].state, "pending");
        assert_eq!(
            fs::read(mount.cache.blobs.join(&pending[0].blob))?,
            expected
        );
        if conflict {
            fs::write(&target, b"online edit")?;
        }
        resume.send(())?;
        if !conflict {
            // A second dispatch proves publication retained the newer timer.
            reached.recv_timeout(TIMEOUT)?;
            assert_eq!(fs::read(&target)?, b"first");
            resume.send(())?;
        }
        uploads.wait_for_folder("/log");
        assert!(!old.exists());
        drop(mount);
        let cache = Cache::open(&state, 0)?;
        if conflict {
            assert_eq!(fs::read(&target)?, b"online edit");
            let saved = cache.pending()?;
            assert_eq!(saved[0].state, "conflict");
            assert_eq!(fs::read(cache.blobs.join(&saved[0].blob))?, expected);
        } else {
            assert!(cache.pending()?.is_empty());
            assert_eq!(fs::read(&target)?, expected);
        }
    }
    Ok(())
}

#[test]
fn timestamp_requests_coalesce_while_sending() -> Result<()> {
    for (conflict, revert) in [(false, false), (false, true), (true, false)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir(&root)?;
        let target = root.join("object");
        fs::write(&target, b"contents")?;
        let (paused, reached) = mpsc::channel();
        let (resume, go) = mpsc::channel();
        let drive = FaultDrive {
            local: Local(root.clone()),
            fault: Fault::PauseTimestamp {
                paused,
                resume: Mutex::new(go),
            },
        };
        let mount = Mount::new(
            Box::new(drive),
            Cache::open(&tmp.path().join("state"), 0)?,
            true,
            Duration::from_secs(60),
        )?
        .with_write_back()?;
        let node = mount.child(INodeNo(1), OsStr::new("object"))?;
        let uploads = mount.uploads.as_ref().unwrap();
        let first = SystemTime::UNIX_EPOCH + Duration::from_secs(123456);
        let latest = if revert {
            first
        } else {
            first + Duration::from_secs(9)
        };
        mount.set_modified(&node, first)?;
        uploads.rescheduler()("/object");
        reached.recv_timeout(TIMEOUT)?;
        for time in [
            first + Duration::from_secs(1),
            first + Duration::from_secs(2),
            latest,
        ] {
            mount.set_modified(&node, time)?;
            assert_eq!(mount.attr(&node)?.mtime, time);
            mount.cache.flush_buffered_times()?;
            assert_eq!(mount.cache.queued_time("/object")?.unwrap().modified, first);
        }
        if conflict {
            fs::write(&target, b"changed elsewhere")?;
        }
        resume.send(())?;
        if !conflict && !revert {
            reached.recv_timeout(TIMEOUT)?;
            assert_eq!(fs::metadata(&target)?.modified()?, first);
            let next = mount.cache.queued_time("/object")?.unwrap();
            assert_eq!(next.modified, latest);
            assert_eq!(
                Some(next.version),
                Local(root.clone()).list("/")?["object"].version
            );
            resume.send(())?;
        }
        uploads.wait_for_folder("/object");
        assert!(reached.try_recv().is_err());
        if conflict {
            assert_eq!(fs::read(&target)?, b"changed elsewhere");
            assert_eq!(
                mount.cache.pending_times()?,
                vec![("/object".into(), "conflict".into())]
            );
            assert_eq!(mount.cache.timestamp("/object")?.unwrap().modified, latest);
        } else {
            assert_eq!(fs::metadata(&target)?.modified()?, latest);
            assert!(mount.cache.timestamp("/object")?.is_none());
        }
    }
    Ok(())
}

#[test]
fn ranged_read_retries_after_timestamp_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("object"), b"contents")?;
    let (applied, reached) = mpsc::channel();
    let (stale, rejected) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let drive = FaultDrive {
        local: Local(root),
        fault: Fault::AppliedTime {
            applied,
            stale,
            resume: Mutex::new(go),
        },
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let node = mount.child(INodeNo(1), OsStr::new("object"))?;
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    mount.set_modified(&node, SystemTime::UNIX_EPOCH + Duration::from_secs(123456))?;
    mount.uploads.as_ref().unwrap().rescheduler()("/object");
    reached.recv_timeout(TIMEOUT)?;
    let mut bytes = [0; 8];
    thread::scope(|scope| -> Result<()> {
        let read = scope.spawn(|| reads::read_prefix(&mount, node.ino, &mut bytes));
        rejected.recv_timeout(TIMEOUT)?;
        resume.send(())?;
        assert_eq!(read.join().unwrap()?, 8);
        Ok(())
    })?;
    assert_eq!(&bytes, b"contents");
    mount.finish(&node, reader, true)?;
    Ok(())
}

#[test]
fn failed_time_publication_retries_locally_before_sending_latest() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    let target = root.join("object");
    fs::write(&target, b"data")?;
    let (paused, reached) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let drive = FaultDrive {
        local: Local(root),
        fault: Fault::PauseTimestamp {
            paused,
            resume: Mutex::new(go),
        },
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let node = mount.child(INodeNo(1), OsStr::new("object"))?;
    let uploads = mount.uploads.as_ref().unwrap();
    let first = SystemTime::UNIX_EPOCH + Duration::from_secs(123456);
    let latest = first + Duration::from_secs(10);
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    mount.set_modified(&node, first)?;
    uploads.rescheduler()("/object");
    reached.recv_timeout(TIMEOUT)?;
    mount.set_modified(&node, latest)?;
    mount.cache.db.lock().execute_batch("CREATE TEMP TRIGGER reject_publication BEFORE UPDATE ON pending_times BEGIN SELECT RAISE(ABORT,'publication failed'); END;")?;
    resume.send(())?;
    uploads.wait_for_publication("/object");
    assert_eq!(mount.attr(&node)?.mtime, latest);
    assert_eq!(fs::metadata(&target)?.modified()?, first);
    mount
        .cache
        .db
        .lock()
        .execute_batch("DROP TRIGGER reject_publication")?;
    // This read sees the old eTag. It must advance and wait for the
    // queued local publication without sending the first update again.
    let mut bytes = [0; 4];
    assert_eq!(reads::read_prefix(&mount, node.ino, &mut bytes)?, 4);
    assert_eq!(&bytes, b"data");
    mount.finish(&node, reader, true)?;
    reached.recv_timeout(TIMEOUT)?;
    let next = mount.cache.queued_time("/object")?.unwrap();
    assert_eq!(next.modified, latest);
    assert_eq!(Some(next.version), Local::item(&target)?.version);
    resume.send(())?;
    uploads.wait_for_folder("/object");
    assert!(mount.cache.timestamp("/object")?.is_none());
    assert_eq!(fs::metadata(target)?.modified()?, latest);
    Ok(())
}
