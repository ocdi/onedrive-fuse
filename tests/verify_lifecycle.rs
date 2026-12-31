//! Keep these tests in a separate binary from tests that spawn the CLI.
//! Between fork and exec, a child can inherit the cache's file descriptors
//! and keep the shutdown lock alive after the parent drops the cache.

use anyhow::Result;
use onedrive_fuse::{
    cache::Cache,
    drive::{Drive, Local},
};
use std::fs;

#[test]
fn startup_waits_for_stopped_snapshot_then_rejects_duplicate_mount() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    drop(Cache::open(&state, 0)?);
    for name in ["index.sqlite-wal", "index.sqlite-shm"] {
        fs::File::options()
            .append(true)
            .create(true)
            .open(state.join(name))?;
    }
    let lifecycle = fs::File::open(&state)?;
    lifecycle.lock_shared()?;
    let owner = fs::File::open(state.join("lock"))?;
    owner.lock_shared()?;
    assert!(
        Cache::try_open_for_diagnostics(&state, 0)
            .err()
            .unwrap()
            .is::<std::fs::TryLockError>()
    );
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| -> Result<()> {
        let startup = scope.spawn(|| {
            tx.send(()).unwrap();
            Cache::open(&state, 0)
        });
        rx.recv()?;
        std::thread::sleep(std::time::Duration::from_millis(50));
        let waiting = !startup.is_finished();
        owner.unlock()?;
        lifecycle.unlock()?;
        assert!(waiting);
        let _cache = startup.join().unwrap()?;
        assert!(Cache::open(&state, 0).is_err());
        Ok(())
    })
}

#[test]
fn mount_can_close_between_verification_snapshots() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let cache = Cache::open(&state, 0)?;
    cache.bind(&drive)?;
    let lifecycle = fs::File::open(&state)?;
    lifecycle.lock()?;
    let error = Cache::verify(&state, "/", false, |_| unreachable!())
        .err()
        .unwrap();
    assert!(error.to_string().contains("Retry verification"));
    lifecycle.unlock()?;
    let report = Cache::verify(&state, "/", false, |expected| {
        assert_eq!(expected, drive.drive_identity());
        drop(cache);
        Ok(Box::new(drive))
    })?;
    assert!(!report.attention);
    Ok(())
}

#[test]
fn waiting_startup_rechecks_settings_before_creating_a_journal() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let settings = tmp.path().join("profile.toml");
    fs::write(&settings, "")?;
    drop(Cache::open(&state, 0)?);
    let lifecycle = fs::File::open(&state)?;
    lifecycle.lock()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| -> Result<()> {
        let waiting = scope.spawn(|| {
            tx.send(()).unwrap();
            Cache::open_checked(&state, 0, true, || {
                anyhow::ensure!(settings.try_exists()?, "Profile removed");
                Ok(())
            })
        });
        rx.recv()?;
        fs::remove_file(&settings)?;
        fs::remove_file(state.join("index.sqlite"))?;
        lifecycle.unlock()?;
        assert_eq!(
            waiting.join().unwrap().err().unwrap().to_string(),
            "Profile removed"
        );
        assert!(!state.join("index.sqlite").exists());
        Ok(())
    })
}
