use super::*;
use crate::drive::Local;

#[test]
fn claimed_lock_delete_stays_busy_even_when_disk_is_full() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    std::fs::create_dir(&drive.0)?;
    let name = ".~lock.sheet.xlsx#";
    std::fs::write(drive.0.join(name), b"original")?;
    let path = format!("/{name}");
    let items = drive.list("/")?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&drive)?;
    let mount =
        Mount::new(Box::new(drive), cache, true, Duration::from_secs(60))?.with_write_back()?;
    mount
        .cache
        .queue_delete(&path, false, items[name].version.as_ref().unwrap())?;
    assert!(mount.cache.claim_delete(&path)?.is_some());
    mount.cache.simulate_space(2000 << 20, 0);
    let node = mount.index.lock().register(path);
    assert_eq!(
        errno(
            mount
                .begin(&node, OpenFlags(libc::O_RDWR), true)
                .unwrap_err()
        ),
        Errno::EBUSY
    );
    Ok(())
}

#[test]
fn offline_write_miss_preserves_other_readable_copies() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    std::fs::create_dir(&drive.0)?;
    std::fs::write(drive.0.join("available"), b"cached")?;
    std::fs::write(drive.0.join("missing"), [0; 8192])?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 1 << 20)?;
    cache.pin(&drive, "/available")?;
    cache.unpin("/available")?;
    drop(cache);
    let cache = Cache::open(&state, 1 << 20)?;
    let mount = Mount::new(cache.offline()?, cache, true, Duration::MAX)?.with_write_back()?;
    mount.cache.simulate_space(2000 << 20, 64 << 20);
    let missing = mount.index.lock().register("/missing".into());
    let err = mount
        .begin(&missing, OpenFlags(libc::O_RDWR), false)
        .unwrap_err();
    assert_eq!(errno(err), Errno::ENETDOWN);
    let available = mount.index.lock().register("/available".into());
    let reader = mount.begin(&available, OpenFlags(libc::O_RDONLY), false)?;
    {
        let guard = available.live.lock();
        let Contents::Complete(file) = &guard.as_ref().unwrap().contents else {
            panic!("offline open evicted the cached file");
        };
        let mut buf = [0; 6];
        file.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"cached");
    }
    mount.finish(&available, reader, true)?;
    Ok(())
}

#[test]
fn failed_revision_directory_sync_resumes_only_the_acknowledged_upload() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    std::fs::create_dir(&remote)?;
    std::fs::write(remote.join("edit"), b"original")?;
    let mount = Mount::new(
        Box::new(Local(remote.clone())),
        Cache::open(&tmp.path().join("state"), 1 << 20)?,
        true,
        Duration::from_secs(30),
    )?
    .with_write_back()?;
    let node = mount.index.lock().register("/edit".into());
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    let replace = |data: &[u8]| -> Result<_> {
        let writer = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), false)?;
        let mut guard = node.live.lock();
        mount.modify(
            &node,
            guard.as_mut().unwrap(),
            false,
            Some(data.len() as u64),
            |file| file.write_all_at(data, 0),
        )?;
        Ok(writer)
    };
    let writer = replace(b"accepted")?;
    mount.finish(&node, writer, true)?;
    let writer = replace(b"failed")?;
    let uploads = mount.uploads.as_ref().unwrap();
    uploads.wait_for_folder("/edit");
    mount.cache.deny_next_revision_sync();
    assert_eq!(
        errno(mount.finish(&node, writer, false).unwrap_err()),
        Errno::ENOSPC
    );
    let saved = mount.cache.queued("/edit")?.unwrap();
    assert_eq!(
        std::fs::read(mount.cache.blobs.join(saved.blob))?,
        b"accepted"
    );
    assert!(mount.finish(&node, writer, true).is_err());
    uploads.wait_for_folder("/edit");
    assert_eq!(std::fs::read(remote.join("edit"))?, b"accepted");
    assert!(mount.cache.unsynced("/edit")?.is_none());
    {
        let guard = node.live.lock();
        let Contents::Complete(file) = &guard.as_ref().unwrap().contents else {
            panic!()
        };
        let mut buf = [0; 8];
        file.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"accepted");
    }
    mount.finish(&node, reader, true)?;
    Ok(())
}

#[test]
fn rejected_first_chunk_blocks_later_writes_and_resumes_previous_upload() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    std::fs::create_dir(&remote)?;
    std::fs::write(remote.join("edit"), b"original")?;
    let mount = Mount::new(
        Box::new(Local(remote.clone())),
        Cache::open(&tmp.path().join("state"), 0)?.with_free_percent(Some(10))?,
        true,
        Duration::from_secs(30),
    )?
    .with_write_back()?;
    let node = mount.index.lock().register("/edit".into());
    let write = |data: &[u8]| {
        let mut guard = node.live.lock();
        mount.modify(
            &node,
            guard.as_mut().unwrap(),
            false,
            Some(data.len() as u64),
            |f| f.write_all_at(data, 0),
        )
    };
    let flags = OpenFlags(libc::O_WRONLY);
    mount.cache.simulate_space(2000 << 20, 300 << 20);
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    let writer = mount.begin(&node, flags, false)?;
    mount.cache.simulate_space(2000 << 20, (64 << 20) + 4096);
    assert_eq!(errno(write(&[0; 8192]).unwrap_err()), Errno::ENOSPC);
    assert!(write(b"x").is_err());
    assert!(mount.finish(&node, writer, true).is_err());
    assert!(mount.cache.unsynced("/edit")?.is_none());
    mount.cache.simulate_space(2000 << 20, 300 << 20);
    let writer = mount.begin(&node, flags, false)?;
    write(b"accepted")?;
    mount.finish(&node, writer, true)?;
    // Fail after admission, before a writer handle exists to run release.
    mount.cache.deny_next_working_copy();
    let truncate = OpenFlags(libc::O_WRONLY | libc::O_TRUNC);
    let rejected = mount.begin(&node, truncate, false);
    assert_eq!(errno(rejected.unwrap_err()), Errno::EDQUOT);
    let writer = mount.begin(&node, flags, false)?;
    mount.cache.simulate_space(2000 << 20, (64 << 20) + 4096);
    // The chunk fits; copying the acknowledged revision does not.
    assert_eq!(errno(write(b"x").unwrap_err()), Errno::ENOSPC);
    mount.cache.simulate_space(2000 << 20, 300 << 20);
    assert!(write(b"y").is_err());
    let uploads = mount.uploads.as_ref().unwrap();
    uploads.wait_for_folder("/edit");
    assert_eq!(std::fs::read(remote.join("edit"))?, b"original");
    assert!(mount.finish(&node, writer, true).is_err());
    uploads.wait_for_folder("/edit");
    assert_eq!(std::fs::read(remote.join("edit"))?, b"accepted");
    let writer = mount.begin(&node, flags, false)?;
    write(b"second save")?;
    mount.finish(&node, writer, true)?;
    let writer = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), false)?;
    write(b"bad")?;
    mount.cache.simulate_space(2000 << 20, 64 << 20);
    assert_eq!(errno(write(b"rejected").unwrap_err()), Errno::ENOSPC);
    uploads.wait_for_folder("/edit");
    assert!(mount.finish(&node, writer, true).is_err());
    uploads.wait_for_folder("/edit");
    let fresh = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    {
        let guard = node.live.lock();
        let Contents::Complete(file) = &guard.as_ref().unwrap().contents else {
            panic!()
        };
        let mut buf = [0; 11];
        file.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"second save");
    }
    assert_eq!(std::fs::read(remote.join("edit"))?, b"second save");
    mount.finish(&node, fresh, true)?;
    mount.finish(&node, reader, true)?;
    Ok(())
}

#[test]
fn failed_chunk_never_uploads_a_prefix_or_replaces_a_queued_save() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    let state = tmp.path().join("state");
    std::fs::create_dir(&remote)?;
    let mount = Mount::new(
        Box::new(Local(remote.clone())),
        Cache::open(&state, 0)?.with_free_percent(Some(10))?,
        true,
        Duration::from_secs(30),
    )?;
    let mut mount = mount;
    // No upload worker or timers. Exercise the same journal and close path.
    mount.uploads = Some(Arc::default());
    let node = mount.index.lock().register("/edit".into());
    let flags = OpenFlags(libc::O_WRONLY | libc::O_TRUNC);
    let write = |data: &[u8]| {
        let mut guard = node.live.lock();
        mount.modify(
            &node,
            guard.as_mut().unwrap(),
            false,
            Some(data.len() as u64),
            |f| f.write_all_at(data, 0),
        )
    };
    let space = |mib| mount.cache.simulate_space(2000 << 20, mib << 20);
    space(100u64);
    let handle = mount.begin(&node, flags, true)?;
    write(b"acknowledged")?;
    mount.finish(&node, handle, true)?;
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    let handle = mount.begin(&node, flags, false)?;
    mount.write_at(&node, 0, b"prefix")?;
    space(64);
    assert_eq!(errno(write(b"rejected").unwrap_err()), Errno::ENOSPC);
    assert!(mount.finish(&node, handle, true).is_err());
    assert!(mount.begin(&node, flags, false).is_err());
    space(100);
    let next = mount.begin(&node, OpenFlags(libc::O_RDWR), false)?;
    assert_eq!(node.live.lock().as_ref().unwrap().rewritten, None);
    mount.finish(&node, next, true)?;
    mount.finish(&node, reader, true)?;
    drop(mount);
    let cache = Cache::open(&state, 0)?;
    let saved = cache.queued("/edit")?.unwrap();
    assert_eq!(
        std::fs::read(cache.blobs.join(saved.blob))?,
        b"acknowledged"
    );
    assert!(!remote.join("edit").exists());
    Ok(())
}

#[test]
fn truncation_and_replacement_snapshot_use_one_save_budget() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    std::fs::create_dir(&remote)?;
    for name in ["dest", "edit"] {
        std::fs::write(remote.join(name), b"original")?;
    }
    let mount = Mount::new(
        Box::new(Local(remote)),
        Cache::open(&tmp.path().join("state"), 0)?.with_free_percent(Some(10))?,
        true,
        Duration::from_secs(30),
    )?;
    let dest = mount.index.lock().register("/dest".into());
    let edit = mount.index.lock().register("/edit".into());
    let reader = mount.begin(&dest, OpenFlags(libc::O_RDONLY), false)?;
    mount.cache.simulate_space(2000 << 20, 64 << 20);
    assert_eq!(
        errno(mount.resize(&edit, None, 0, None).unwrap_err()),
        Errno::ENOSPC
    );
    assert!(mount.cache.unsynced("/edit")?.is_none());
    mount.cache.simulate_space(2000 << 20, (64 << 20) + 4096);
    mount.mutation_item(&dest, true)?;
    {
        let guard = dest.live.lock();
        let Contents::Complete(file) = &guard.as_ref().unwrap().contents else {
            panic!()
        };
        let mut buf = [0; 8];
        file.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"original");
    }
    mount.resize(&edit, None, 0, None)?;
    mount.finish(&dest, reader, true)?;
    Ok(())
}
