use anyhow::Result;
use onedrive_fuse::{
    cache::{Cache, Window},
    drive::{Drive, Local},
};
use std::{fs, os::unix::fs::FileExt};

#[test]
fn ranges_span_boundaries_handle_eof_and_reject_changed_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let cache = Cache::open(&state, 1024 * 1024)?;
    cache.bind(&drive)?;
    let block = 256 * 1024;
    let data: Vec<_> = (0..block * 6 + 13).map(|n| (n % 251) as u8).collect();
    let file = drive.0.join("a");
    fs::write(&file, &data)?;
    let old = drive.list("/")?.remove("a").unwrap();
    let mut window = Window::default();
    let mut buf = [0; 17];
    let offset = block - 7;
    assert_eq!(
        cache.read_range(&drive, "/a", &old, &mut window, offset as u64, &mut buf)?,
        17
    );
    assert_eq!(buf, data[offset..offset + 17]);
    let tail = (block * 6) as u64;
    assert_eq!(
        cache.read_range(&drive, "/a", &old, &mut window, tail, &mut buf)?,
        13
    );
    assert_eq!(&buf[..13], &data[tail as usize..]);
    assert_eq!(
        cache.read_range(&drive, "/a", &old, &mut window, u64::MAX, &mut buf)?,
        0
    );
    fs::write(&file, b"replacement")?;
    assert!(
        cache
            .read_range(
                &drive,
                "/a",
                &old,
                &mut window,
                (block * 4) as u64,
                &mut buf
            )
            .is_err()
    );
    let new = drive.list("/")?.remove("a").unwrap();
    assert_eq!(
        cache.read_range(&drive, "/a", &new, &mut Window::default(), 0, &mut buf)?,
        11
    );
    assert_eq!(&buf[..11], b"replacement");
    assert_eq!(fs::read_dir(state.join("files"))?.count(), 1);
    Ok(())
}

#[test]
fn range_cache_evicts_the_least_recently_read_extent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let block = 256 * 1024;
    let cache = Cache::open(&state, block * 2)?;
    cache.bind(&drive)?;
    fs::File::create(drive.0.join("a"))?.set_len(block * 6)?;
    let item = drive.list("/")?.remove("a").unwrap();
    let mut one = [0];
    for index in [0, 2, 0, 4] {
        cache.read_range(
            &drive,
            "/a",
            &item,
            &mut Window::default(),
            index * block,
            &mut one,
        )?;
    }
    assert_eq!(fs::read_dir(state.join("files"))?.count(), 2);
    // Removing the test source makes cache hits distinguishable from downloads.
    fs::remove_file(drive.0.join("a"))?;
    for index in [0, 4] {
        cache.read_range(
            &drive,
            "/a",
            &item,
            &mut Window::default(),
            index * block,
            &mut one,
        )?;
    }
    assert!(
        cache
            .read_range(
                &drive,
                "/a",
                &item,
                &mut Window::default(),
                2 * block,
                &mut one
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn eviction_only_removes_closed_clean_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("a"), b"old")?;
    let drive = Local(root);
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    cache.bind(&drive)?;
    let list = drive.list("/")?;
    let file = cache.acquire(&drive, "/a", list.get("a"), false, false)?;
    cache.evict()?;
    assert_eq!(fs::read_dir(state.join("files"))?.count(), 1);
    drop(file);
    cache.release("/a")?;
    assert_eq!(fs::read_dir(state.join("files"))?.count(), 0);
    Ok(())
}

#[test]
fn conflict_survives_restart_until_rescued() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let remote = drive.0.join("a");
    fs::write(&remote, "old")?;
    let state = tmp.path().join("state");
    {
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        assert!(Cache::open(&state, 0).is_err());
        let list = drive.list("/")?;
        let file = cache.acquire(&drive, "/a", list.get("a"), false, true)?;
        cache.start_edit("/a")?;
        file.write_all_at(b"new", 0)?;
        fs::write(&remote, "other device")?;
        assert!(cache.upload(&drive, "/a").is_err());
        cache.release("/a")?;
    }
    let cache = Cache::open(&state, 0)?;
    assert!(cache.bind(&Local(tmp.path().to_owned())).is_err());
    assert_eq!(cache.pending()?[0].state, "conflict");
    let local = cache.unsynced("/a")?;
    let _reader = cache.acquire(&drive, "/a", local.as_ref(), false, false)?;
    assert!(cache.start_edit("/a").is_err());
    cache.release("/a")?;
    assert!(cache.rescue("/a", &remote).is_err());
    let saved = tmp.path().join("recovered");
    cache.rescue("/a", &saved)?;
    assert_eq!(fs::read_to_string(saved)?, "new");
    assert_eq!(fs::read_to_string(remote)?, "other device");
    assert!(cache.pending()?.is_empty());
    Ok(())
}

#[test]
fn retry_completed_writes_only() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let state = tmp.path().join("state");
    {
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        let a = cache.acquire(&drive, "/a", None, false, true)?;
        a.write_all_at(b"save", 0)?;
        fs::remove_dir(&drive.0)?;
        assert!(cache.upload(&drive, "/a").is_err());
        let b = cache.acquire(&drive, "/b", None, false, true)?;
        b.write_all_at(b"incomplete", 0)?;
    }
    fs::create_dir(&drive.0)?;
    let cache = Cache::open(&state, 0)?;
    cache.bind(&drive)?;
    let edits = cache.pending()?;
    assert_eq!(edits[0].state, "pending");
    assert_eq!(edits[1].state, "interrupted");
    cache.upload(&drive, "/a")?;
    assert!(cache.upload(&drive, "/b").is_err());
    cache.evict()?;
    assert_eq!(fs::read(drive.0.join("a"))?, b"save");
    assert!(!drive.0.join("b").exists());
    assert_eq!(cache.pending()?.len(), 1);
    Ok(())
}
