use super::*;
use crate::drive::Local;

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
    let handle = mount.begin(&node, flags, false)?;
    write(b"prefix")?;
    space(64);
    assert_eq!(errno(write(b"rejected").unwrap_err()), Errno::ENOSPC);
    assert!(mount.finish(&node, handle, true).is_err());
    assert!(mount.begin(&node, flags, false).is_err());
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
        errno(mount.resize(&edit, None, 0).unwrap_err()),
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
    mount.resize(&edit, None, 0)?;
    mount.finish(&dest, reader, true)?;
    Ok(())
}
