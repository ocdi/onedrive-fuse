use anyhow::Result;
use onedrive_fuse::{
    cache::{Cache, Window},
    drive::{Drive, Local},
};
use std::{fs, io::Write, path::Path, process::Command};

fn verify(root: &Path, target: &str, success: bool) -> Result<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_onedrive-fuse"))
        .env("HOME", root)
        .env("TMPDIR", root.join("remote/nonexistent"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .arg("--state")
        .arg(root.join("state"))
        .args(["verify", target, "--details", "--local"])
        .arg(root.join("remote"))
        .output()?;
    let report = String::from_utf8(output.stdout)?;
    assert_eq!(
        output.status.success(),
        success,
        "{report} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(report)
}

#[test]
fn cancelled_delete_is_history_but_pending_delete_needs_attention() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let state = root.join("state");
    let drive = Local(root.join("remote"));
    fs::create_dir_all(drive.0.join("docs/sub"))?;
    fs::write(drive.0.join("docs/file"), b"saved")?;
    let cache = Cache::open(&state, 1024)?;
    cache.bind(&drive)?;
    let item = &drive.list("/docs")?["file"];
    cache.acquire(&drive, "/docs/file", Some(item), false, false)?;
    let db = rusqlite::Connection::open(state.join("index.sqlite"))?;
    db.execute(
        "INSERT INTO delete_notices VALUES('/docs/sub','unsupported',unixepoch())",
        [],
    )?;
    let report = verify(root, "/docs", true)?;
    assert!(report.contains("Metadata only\t\"/docs/file\""));
    assert!(!report.contains("Journal:") && !report.contains("Keep the cache"));
    assert_eq!(Cache::live_report(&state)?.delete_notices.len(), 1);

    db.execute(
        "INSERT INTO pending_deletes VALUES('/docs/file','/docs',0,'id','etag','queued')",
        [],
    )?;
    let report = verify(root, "/docs", false)?;
    assert!(report.contains("Journal: delete-queued\t\"/docs/file\""));
    assert!(!report.contains("delete-cancelled"));
    let status = Cache::live_report(&state)?;
    assert_eq!(status.deletes.len(), 1);
    assert_eq!(status.delete_notices.len(), 1);
    Ok(())
}

#[test]
fn verifies_scoped_live_and_unmounted_cache_without_recovery() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let state = root.join("state");
    let drive = Local(root.join("remote"));
    fs::create_dir_all(drive.0.join("Docs/sub"))?;
    fs::create_dir_all(drive.0.join("Docs2"))?;
    fs::write(drive.0.join("Docs/sub/full"), "hello")?;
    fs::write(drive.0.join("Docs/online"), "remote")?;
    fs::File::create(drive.0.join("Docs/movie"))?.set_len(1024 * 1024)?;
    assert!(verify(root, "/Docs", false)?.is_empty());
    assert!(!state.exists());
    let cache = Cache::open(&state, 8 * 1024 * 1024)?;
    cache.bind(&drive)?;
    let item = &drive.list("/Docs/sub")?["full"];
    cache.acquire(&drive, "/Docs/sub/full", Some(item), false, false)?;
    cache.read_range(
        &drive,
        "/Docs/movie",
        &drive.list("/Docs")?["movie"],
        &mut Window::default(),
        0,
        &mut [0; 32],
    )?;
    cache
        .acquire(&drive, "/Docs2/private", None, true, true)?
        .write_all(b"edit")?;
    let db = rusqlite::Connection::open(state.join("index.sqlite"))?;
    let touched = || {
        db.query_row(
            "SELECT touched FROM files WHERE path='/Docs/sub/full'",
            [],
            |r| r.get::<_, i64>(0),
        )
    };
    let before = touched()?;
    let report = verify(root, "/Docs", true)?;
    assert!(report.contains("Metadata only\t\"/Docs/sub/full\""));
    assert!(report.contains("Ranges only\t\"/Docs/movie\""));
    assert!(report.contains("Online only\t\"/Docs/online\""));
    assert!(!report.contains("Docs2"));
    db.execute("INSERT INTO ranges(path,id,etag,start,size,blob,touched) VALUES('/Docs/sub/full','old','old',0,1,'stale',0)", [])?;
    let mixed = verify(root, "/Docs/sub/full", false)?;
    assert!(mixed.contains("Metadata only\t\"/Docs/sub/full\""));
    assert!(mixed.contains("Preview version changed\t\"/Docs/sub/full\""));
    db.execute("DELETE FROM ranges WHERE blob='stale'", [])?;
    db.execute("INSERT INTO ranges(path,id,etag,start,size,blob,touched)
        SELECT path,id,'older',900000,32,'old-range',touched FROM ranges WHERE path='/Docs/movie' LIMIT 1", [])?;
    assert!(verify(root, "/Docs/movie", false)?.contains("Version changed\t\"/Docs/movie\""));
    db.execute("DELETE FROM ranges WHERE blob='old-range'", [])?;
    fs::remove_file(drive.0.join("Docs/movie"))?;
    fs::create_dir(drive.0.join("Docs/movie"))?;
    assert!(verify(root, "/Docs/movie", false)?.contains("Version changed\t\"/Docs/movie\""));
    assert_eq!(touched()?, before);
    assert!(!verify(root, "/Docs/sub/full", true)?.contains("movie"));
    assert!(verify(root, "/Docs/../Docs2", false)?.is_empty());
    assert!(verify(root, "/absent", false)?.is_empty());
    drop(cache);
    // Make the writable connection the last one to close. A final
    // read-only lookup connection can otherwise leave sidecars behind.
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    drop(db);
    let before = directory_contents(&state)?;
    assert!(!state.join("index.sqlite-wal").exists());
    let report = verify(root, "/Docs2/private", false)?;
    assert_eq!(before, directory_contents(&state)?);
    assert!(report.contains("Pending edits") && report.contains("editing"));
    assert_eq!(Cache::live_status(&state)?[0].state, "editing");
    assert_eq!(
        fs::read(
            state
                .join("files")
                .join(&Cache::live_status(&state)?[0].blob)
        )?,
        b"edit"
    );
    Ok(())
}

fn directory_contents(
    dir: &Path,
) -> Result<std::collections::BTreeMap<std::ffi::OsString, Vec<u8>>> {
    let mut files = std::collections::BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.insert(entry.file_name(), fs::read(entry.path())?);
        }
    }
    Ok(files)
}

#[test]
fn stopped_snapshot_reads_uncheckpointed_writes_without_creating_sidecars() -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let drive = Local(root.join("remote"));
    fs::create_dir(&drive.0)?;
    let live = root.join("live");
    let cache = Cache::open(&live, 0)?;
    cache.bind(&drive)?;
    cache
        .acquire(&drive, "/saved", None, true, true)?
        .write_all(b"pending")?;
    let state = root.join("state");
    fs::DirBuilder::new().mode(0o700).create(&state)?;
    fs::create_dir(state.join("files"))?;
    for name in ["index.sqlite", "index.sqlite-wal", "lock"] {
        fs::copy(live.join(name), state.join(name))?;
    }
    let blob = &cache.pending()?[0].blob;
    fs::copy(
        live.join("files").join(blob),
        state.join("files").join(blob),
    )?;
    drop(cache);
    let before = directory_contents(&state)?;
    assert!(verify(root, "/saved", false)?.contains("Pending edits"));
    assert_eq!(before, directory_contents(&state)?);
    Ok(())
}

#[test]
fn verification_rejects_log_file_before_opening_it() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let log = tmp.path().join("log");
    let output = Command::new(env!("CARGO_BIN_EXE_onedrive-fuse"))
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path())
        .args(["verify", "/", "--log-file"])
        .arg(&log)
        .output()?;
    assert!(!output.status.success() && !log.exists());
    assert!(String::from_utf8(output.stderr)?.contains("does not accept --log-file"));
    fs::write(&log, b"keep me")?;
    for slot in ["read", "write"] {
        let missing = Command::new(env!("CARGO_BIN_EXE_onedrive-fuse"))
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path())
            .args(["verify", "/", "--credential-slot", slot])
            .output()?;
        assert!(String::from_utf8(missing.stderr)?.contains("requires --remember"));
        let output = Command::new(env!("CARGO_BIN_EXE_onedrive-fuse"))
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path())
            .args(["verify", "/", "--credential-slot", slot, "--log-file"])
            .arg(&log)
            .output()?;
        assert!(String::from_utf8(output.stderr)?.contains("does not accept --log-file"));
        assert_eq!(fs::read(&log)?, b"keep me");
    }
    Ok(())
}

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
fn local_only_roots_hide_online_and_cached_descendants() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let state = root.join("state");
    let drive = Local(root.join("remote"));
    fs::create_dir_all(drive.0.join("shadow"))?;
    fs::write(drive.0.join("shadow/hidden"), b"online")?;
    let cache = Cache::open(&state, 1024)?;
    cache.bind(&drive)?;
    let item = &drive.list("/shadow")?["hidden"];
    cache.acquire(&drive, "/shadow/hidden", Some(item), false, false)?;
    let db = rusqlite::Connection::open(state.join("index.sqlite"))?;
    db.execute("INSERT INTO local_dirs VALUES('/shadow','test')", [])?;
    let text = verify(root, "/", true)?;
    assert!(text.contains("Local-only folder skipped") && !text.contains("hidden"));
    assert!(verify(root, "/shadow/hidden", false)?.is_empty());
    Ok(())
}

#[test]
fn reports_missing_stale_and_damaged_copies_and_rejects_wrong_drive() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let state = root.join("state");
    let drive = Local(root.join("remote"));
    fs::create_dir_all(drive.0.join("sub"))?;
    for name in ["stale", "gone", "short", "missing", "link"] {
        fs::write(drive.0.join("sub").join(name), "data")?;
    }
    let cache = Cache::open(&state, 0)?;
    cache.pin(&drive, "/sub")?;
    let db = rusqlite::Connection::open(state.join("index.sqlite"))?;
    let blob = |name: &str| -> Result<_> {
        let file: String = db.query_row(
            "SELECT blob FROM files WHERE path=?",
            [format!("/sub/{name}")],
            |r| r.get(0),
        )?;
        Ok(state.join("files").join(file))
    };
    fs::write(drive.0.join("sub/stale"), "different")?;
    fs::remove_file(drive.0.join("sub/gone"))?;
    fs::write(drive.0.join("sub/new"), "new")?;
    fs::write(blob("short")?, "x")?;
    fs::remove_file(blob("missing")?)?;
    fs::remove_file(blob("link")?)?;
    std::os::unix::fs::symlink(drive.0.join("sub/link"), blob("link")?)?;
    let report = verify(root, "/sub", false)?;
    for label in [
        "Version changed",
        "Not listed online",
        "Size/checksum mismatch",
        "Copy unavailable",
        "Missing pinned copy",
    ] {
        assert!(report.contains(label), "{report}");
    }
    assert!(report.contains("Copy unavailable\t\"/sub/link\""));
    assert_eq!(fs::read(blob("short")?)?, b"x");
    assert!(!blob("missing")?.exists());
    db.execute("UPDATE pins SET complete=0 WHERE path='/sub'", [])?;
    let incomplete = verify(root, "/sub/new", false)?;
    assert!(incomplete.contains("Incomplete pin") && incomplete.contains("Missing pinned copy"));
    assert!(
        Cache::verify(&state, "/", false, |_| Ok(Box::new(Local(
            root.join("wrong")
        ))))
        .is_err()
    );
    Ok(())
}

#[test]
fn verification_rejects_a_changed_journal_and_reports_conflicts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let state = root.join("state");
    let drive = Local(root.join("remote"));
    fs::create_dir(&drive.0)?;
    let cache = Cache::open(&state, 0)?;
    cache.bind(&drive)?;
    let result = Cache::verify(&state, "/", false, |_| {
        cache
            .acquire(&drive, "/new", None, true, true)?
            .write_all(b"local")?;
        Ok(Box::new(Local(drive.0.clone())))
    });
    assert!(result.err().unwrap().to_string().contains("Cache changed"));
    fs::write(drive.0.join("new"), "other")?;
    assert!(cache.upload(&drive, "/new").is_err());
    let report = verify(root, "/new", false)?;
    assert!(report.contains("Conflicts") && report.contains("occupied"));
    assert_eq!(cache.pending()?[0].state, "conflict");
    assert_eq!(fs::read(drive.0.join("new"))?, b"other");
    fs::remove_file(drive.0.join("new"))?;
    fs::create_dir(drive.0.join("new"))?;
    fs::write(drive.0.join("new/report"), "remote")?;
    assert!(verify(root, "/new/report", false)?.contains("ancestor file (conflict)\t\"/new\""));
    Ok(())
}
