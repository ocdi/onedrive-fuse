use anyhow::Result;
use onedrive_fuse::{
    cache::Cache,
    drive::{Drive, Local},
};
use std::{fs, os::unix::fs::FileExt};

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
        cache.mark("/a", "editing")?;
        file.write_all_at(b"new", 0)?;
        fs::write(&remote, "other device")?;
        assert!(cache.upload(&drive, "/a").is_err());
        cache.release("/a")?;
    }
    let cache = Cache::open(&state, 0)?;
    assert!(cache.bind(&Local(tmp.path().to_owned())).is_err());
    assert_eq!(cache.pending()?[0].state, "conflict");
    assert!(cache.rescue("/a", &remote).is_err());
    let saved = tmp.path().join("recovered");
    cache.rescue("/a", &saved)?;
    assert_eq!(fs::read_to_string(saved)?, "new");
    assert_eq!(fs::read_to_string(remote)?, "other device");
    assert!(cache.pending()?.is_empty());
    Ok(())
}
