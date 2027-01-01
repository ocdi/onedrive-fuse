//! Real kernel integration test. Run with `cargo test --test mount -- --ignored`.
use anyhow::{Result, ensure};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

// --state isolates the cache, but offline mounts still load the profile,
// including its log path and local-only rules. Keep those in the fixture too.
fn client(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pilvora"));
    cmd.env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("PILVORA_STATE")
        .env_remove("PILVORA_TENANT")
        .env_remove("PILVORA_CLIENT_ID");
    cmd
}

#[test]
fn named_profiles_do_not_share_state() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for name in ["personal", "work"] {
        let result = client(tmp.path())
            .arg("--state")
            .arg(tmp.path())
            .args(["--profile", name, "status"])
            .output()?;
        assert!(result.status.success());
        assert!(
            tmp.path()
                .join("profiles")
                .join(name)
                .join("index.sqlite")
                .exists()
        );
    }
    let invalid = client(tmp.path())
        .arg("--state")
        .arg(tmp.path())
        .args(["--profile", "../outside", "status"])
        .output()?;
    assert!(!invalid.status.success());
    Ok(())
}

struct Session {
    child: Child,
    mount: PathBuf,
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let unmounted = Command::new("fusermount3")
                .arg("-u")
                .arg(&self.mount)
                .status()
                .is_ok_and(|s| s.success());
            if !unmounted {
                let _ = Command::new("fusermount3")
                    .arg("-uz")
                    .arg(&self.mount)
                    .status();
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        }
    }
}

fn start(root: &Path, write: bool) -> Result<Session> {
    start_with_ttl(root, write, "0")
}

fn start_with_ttl(root: &Path, write: bool, ttl: &str) -> Result<Session> {
    start_config(root, write, ttl, false)
}

fn start_cached(root: &Path) -> Result<Session> {
    start_config(root, true, "60", true)
}

#[test]
#[ignore = "requires FUSE"]
fn completion_history_survives_open_handles_and_reordered_reads() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let mount = root.join("mnt");
    let remote = root.join("remote");
    fs::create_dir(&mount)?;
    fs::create_dir(&remote)?;
    for name in ["notes", "reordered", "writable"] {
        fs::write(remote.join(name), vec![42; 128 * 1024])?;
    }
    let _session = start_with_ttl(root, true, "60")?;
    let db = rusqlite::Connection::open(root.join("state/profiles/default/index.sqlite"))?;
    let count = |path: &str| -> rusqlite::Result<i64> {
        db.query_row(
            "SELECT count(*) FROM sync_history WHERE operation='download' AND path=?",
            [path],
            |row| row.get(0),
        )
    };
    let wait_for_history = |path: &str| -> Result<()> {
        let start = Instant::now();
        while count(path)? == 0 {
            ensure!(
                start.elapsed() < Duration::from_secs(3),
                "missing completion while reader is open"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(count(path)?, 1);
        Ok(())
    };
    let mut buf = vec![0; 64 * 1024];
    let open = File::open(mount.join("notes"))?;
    open.read_exact_at(&mut buf, 0)?;
    wait_for_history("/notes")?;
    open.read_exact_at(&mut buf, 65536)?;
    wait_for_history("/notes")?;
    open.read_exact_at(&mut buf, 0)?;
    drop(open);
    let reordered = File::open(mount.join("reordered"))?;
    reordered.read_exact_at(&mut buf, 65536)?;
    reordered.read_exact_at(&mut buf, 0)?;
    wait_for_history("/reordered")?;
    let _editor = OpenOptions::new()
        .read(true)
        .write(true)
        .open(mount.join("writable"))?;
    assert_eq!(count("/writable")?, 1);
    assert_eq!(count("/notes")?, 1);
    Ok(())
}

#[test]
#[ignore = "requires FUSE"]
fn completion_history_counts_full_read_ahead_without_duplicate_downloads() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let mount = root.join("mnt");
    let remote = root.join("remote");
    fs::create_dir(&mount)?;
    fs::create_dir(&remote)?;
    let contents = vec![42; 320 * 1024];
    fs::write(remote.join("notes"), &contents)?;
    fs::write(remote.join("preview"), &contents)?;
    {
        let _session = start_with_ttl(root, true, "60")?;
        File::open(mount.join("preview"))?.read_exact_at(&mut [0; 512], 0)?;
        assert_eq!(fs::read(mount.join("notes"))?, contents);
        fs::write(mount.join("created"), b"saved")?;
    }
    let db = rusqlite::Connection::open(root.join("state/profiles/default/index.sqlite"))?;
    let preview = || {
        db.query_row(
            "SELECT operation,size FROM sync_history WHERE path='/preview'",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
    };
    assert_eq!(preview()?, ("download".into(), contents.len() as i64));
    assert_eq!(
        db.query_row(
            "SELECT read_bytes,retrieved FROM sync_history WHERE path='/preview'",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        )?,
        (512, contents.len() as i64)
    );
    {
        let _session = start_with_ttl(root, true, "60")?;
        assert_eq!(fs::read(mount.join("notes"))?, contents);
        assert_eq!(fs::read(mount.join("preview"))?, contents);
    }
    assert_eq!(preview()?, ("download".into(), contents.len() as i64));
    let rows = db
        .prepare("SELECT operation,path FROM sync_history WHERE at>0 ORDER BY operation,path")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        rows,
        [
            ("download".into(), "/notes".into()),
            ("download".into(), "/preview".into()),
            ("upload".into(), "/created".into())
        ]
    );
    Ok(())
}

fn start_config(root: &Path, write: bool, ttl: &str, write_back: bool) -> Result<Session> {
    let mount = root.join("mnt");
    let mut cmd = client(root);
    cmd.arg("--state")
        .arg(root.join("state"))
        .arg("--log-file")
        .arg(root.join("events.log"))
        .arg("mount")
        .arg(&mount)
        .arg("--local")
        .arg(root.join("remote"))
        .args(["--ttl", ttl]);
    if write {
        cmd.arg("--write");
    }
    if write_back {
        cmd.args(["--write-back", "--cache-mib", "0"]);
    }
    start_command(cmd, mount)
}

fn start_command(mut cmd: Command, mount: PathBuf) -> Result<Session> {
    let mut session = Session {
        child: cmd.spawn()?,
        mount,
    };
    let start = Instant::now();
    loop {
        // A cached lookup can still succeed on a disconnected mount.
        // Require a fresh directory read from the new session.
        match fs::read_dir(&session.mount).and_then(|entries| {
            for entry in entries {
                if entry?.file_name() == "notes" {
                    return Ok(true);
                }
            }
            Ok(false)
        }) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => {}
            // The mount can become visible before the new FUSE session is
            // ready. Keep this grace period short so real denials still fail.
            Err(e)
                if e.raw_os_error() == Some(libc::EACCES)
                    && start.elapsed() < Duration::from_millis(500) => {}
            Err(e) => return Err(e.into()),
        }
        ensure!(
            session.child.try_wait()?.is_none(),
            "Mount exited at startup"
        );
        ensure!(start.elapsed().as_secs() < 5, "Mount timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(session)
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn saved_profile_mount_and_read_only_override() -> Result<()> {
    let tmp = write_back_fixture()?;
    let home = tmp.path();
    let profile = home.join("config/pilvora/profiles/demo.toml");
    fs::create_dir_all(profile.parent().unwrap())?;
    fs::write(
        &profile,
        "local = '~/remote'\nmountpoint = '~/mnt'\nmode = 'write-back'\nstate = '~/state'\nttl = 31\nlog_file = '~/events.log'\n",
    )?;
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600))?;
    let mount = |flags: &[&str]| {
        let mut cmd = client(home);
        cmd.args(["--profile", "demo", "mount"]).args(flags);
        start_command(cmd, home.join("mnt"))
    };
    {
        let _session = mount(&["--read-only", "--ttl", "6"])?;
        assert!(fs::write(home.join("mnt/notes"), "denied").is_err());
    }
    {
        let _session = mount(&[])?;
        fs::write(home.join("mnt/notes"), "configured")?;
    }
    let log = fs::read_to_string(home.join("events.log"))?;
    assert!(log.contains("writable=false metadata_ttl_s=6"));
    assert!(log.contains("writable=true metadata_ttl_s=31"));
    assert!(log.contains("write-back queued"));
    assert_eq!(fs::read(home.join("remote/notes"))?, b"configured");
    assert!(home.join("state/profiles/demo/index.sqlite").exists());
    Ok(())
}

fn fake_search_helper(root: &Path) -> Result<()> {
    let tool = root.join("pilvora-baloo");
    fs::write(
        &tool,
        r#"#!/usr/bin/python3
import json, os, pathlib, sys
root = pathlib.Path.home()
entries = {'mnt':'exclusion', 'mnt/docs':'parent', 'mnt/docs/sub':'child'}
owned = set()
for line in sys.stdin:
    paths = json.loads(line)
    if isinstance(paths, dict):
        assert paths['wanted'] == [] and paths['removed'] == [str(root / 'mnt/docs/sub')]
        owned.add(root / 'child')
        paths = paths['wanted']
    if (root / 'check-replay').exists():
        assert not os.path.ismount(root / 'mnt')
        (root / 'check-replay').unlink()
    if (root / 'busy').exists():
        (root / 'busy').unlink()
        print('-', end='', flush=True)
        continue
    for folder, entry in entries.items():
        flag = root / entry
        if str(root / folder) in paths:
            if not flag.exists():
                flag.touch()
                owned.add(flag)
        elif flag in owned:
            flag.unlink()
            owned.remove(flag)
    print('+', end='', flush=True)
    if (root / 'crash').exists():
        (root / 'crash').unlink()
        os._exit(1)
for flag in owned:
    flag.unlink()
"#,
    )?;
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and python3"]
fn search_exclusions_are_scoped_to_the_mount() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let remote = root.join("remote");
    fs::create_dir(remote.join("nested"))?;
    let marker = m.join(".trackerignore");
    let config = root.join("config/pilvora/profiles/default.toml");
    fs::create_dir_all(config.parent().unwrap())?;
    fs::write(&config, "local = '~/remote'\nprevent_indexing = true\n")?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    fake_search_helper(root)?;
    let exclusion = root.join("exclusion");
    let mount = |flags: &[&str]| {
        let mut cmd = client(root);
        cmd.env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .arg("mount")
            .arg(&m)
            .args(["--ttl", "0"])
            .args(flags);
        start_command(cmd, m.clone())
    };
    {
        let _session = mount(&["--allow-indexing"])?;
        assert!(!marker.try_exists()? && !exclusion.try_exists()?);
    }
    {
        let _session = mount(&["--write", "--write-back"])?;
        assert!(exclusion.is_file());
        assert!(!fs::read_dir(&m)?.any(|e| e.unwrap().path() == marker));
        assert_eq!(fs::read(&marker)?, b"");
        assert!(!m.join("nested/.trackerignore").try_exists()?);
        assert!(fs::write(&marker, "blocked").is_err());
        assert!(fs::remove_file(&marker).is_err());
        assert!(fs::rename(&marker, m.join("copy")).is_err());
        assert!(fs::rename(m.join("notes"), &marker).is_err());
        assert_eq!(fs::read(m.join("notes"))?, b"before");
    }
    assert!(!exclusion.try_exists()?);
    assert!(!remote.join(".trackerignore").try_exists()?);
    fs::write(&exclusion, "existing")?;
    fs::write(remote.join(".trackerignore"), "real")?;
    {
        let _session = mount(&["--read-only"])?;
        assert_eq!(fs::read(&marker)?, b"real");
        assert_eq!(
            fs::read_dir(&m)?
                .filter(|e| e.as_ref().unwrap().path() == marker)
                .count(),
            1
        );
    }
    assert_eq!(fs::read(&exclusion)?, b"existing");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and gio"]
fn no_trash_is_opt_in_and_never_uploads_a_marker() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let remote = root.join("remote");
    let name = format!(".Trash-{}", rustix::process::geteuid().as_raw());
    let marker = m.join(&name);
    let config = root.join("config/pilvora/profiles/default.toml");
    fs::create_dir_all(config.parent().unwrap())?;
    fs::write(&config, "local = '~/remote'\n")?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    fs::create_dir(remote.join("nested"))?;
    fs::write(remote.join("nested/notes"), "other")?;
    let mount = |flags: &[&str]| {
        let mut cmd = client(root);
        cmd.arg("--state")
            .arg(root.join("state"))
            .arg("mount")
            .arg(&m)
            .args(["--ttl", "0"])
            .args(flags);
        start_command(cmd, m.clone())
    };
    let gio = || {
        let mut cmd = Command::new("gio");
        cmd.env("HOME", root)
            .env("XDG_DATA_HOME", root)
            .env("GIO_USE_VFS", "local")
            .env("LC_ALL", "C");
        cmd
    };
    let can_trash = |file: &str| -> Result<bool> {
        let result = gio()
            .args(["info", "-a", "access::can-trash,access::can-delete"])
            .arg(m.join(file))
            .output()?;
        let info = String::from_utf8(result.stdout)?;
        ensure!(
            result.status.success() && info.contains("access::can-delete: TRUE"),
            "{info}"
        );
        ensure!(info.contains("access::can-trash:"), "{info}");
        Ok(info.contains("access::can-trash: TRUE"))
    };
    {
        let _session = mount(&["--write"])?;
        assert!(!marker.try_exists()?);
        assert!(can_trash("notes")?);
    }
    {
        let _session = mount(&["--write", "--write-back", "--no-trash"])?;
        assert!(!can_trash("notes")?);
        assert!(!can_trash("nested/notes")?);
        assert!(marker.is_file());
        assert_eq!(fs::read_dir(&m)?.count(), 2);
        assert!(!m.join("nested").join(&name).try_exists()?);
        assert!(fs::create_dir(&marker).is_err());
        assert!(fs::write(&marker, "blocked").is_err());
        assert!(fs::remove_file(&marker).is_err());
        assert!(fs::rename(&marker, m.join("copy")).is_err());
        assert!(fs::rename(m.join("nested/notes"), &marker).is_err());
        assert!(
            !gio()
                .arg("trash")
                .arg(m.join("notes"))
                .output()?
                .status
                .success()
        );
        assert_eq!(fs::read(m.join("notes"))?, b"before");
        assert_eq!(fs::read(m.join("nested/notes"))?, b"other");
        fs::write(m.join("normal"), "still writable")?;
    }
    assert_eq!(fs::read(remote.join("normal"))?, b"still writable");
    assert!(!remote.join(&name).try_exists()?);
    assert!(!remote.join(".Trash").try_exists()?);
    fs::write(config, "local = '~/remote'\nno_trash = true\n")?;
    {
        let _session = mount(&["--write", "--trash"])?;
        assert!(!marker.try_exists()?);
        assert!(can_trash("notes")?);
    }
    {
        let _session = mount(&["--read-only"])?;
        assert!(!marker.try_exists()?);
    }
    {
        let _session = mount(&["--write"])?;
        assert!(!can_trash("notes")?);
        // A genuine folder arriving after the probe must remain accessible.
        fs::create_dir(remote.join(&name))?;
        fs::write(remote.join(&name).join("saved"), "restore me")?;
        assert!(can_trash("notes")?);
        assert_eq!(fs::read(marker.join("saved"))?, b"restore me");
        fs::rename(&marker, m.join("old trash"))?;
        assert!(!can_trash("notes")?);
        fs::write(remote.join(&name), "real file")?;
        assert_eq!(fs::read(&marker)?, b"real file");
    }
    assert_eq!(fs::read(remote.join("old trash/saved"))?, b"restore me");
    assert_eq!(fs::read(remote.join(name))?, b"real file");
    Ok(())
}

fn status(root: &Path) -> Result<String> {
    let out = client(root)
        .arg("--state")
        .arg(root.join("state"))
        .arg("status")
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn wait_status(root: &Path, text: &str, count: usize) -> Result<()> {
    let start = Instant::now();
    while status(root)?.matches(text).count() != count {
        ensure!(
            start.elapsed().as_secs() < 8,
            "Expected {count} × {text}: {}",
            status(root)?
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    Ok(())
}

#[path = "support/onlyoffice.rs"]
mod fixture;

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn onlyoffice_truncate_publishes_complete_saves_before_close() -> Result<()> {
    // Other tests fork clients. Their inherited descriptor closes would
    // inject unrelated FUSE FLUSH requests into this writer's sequence.
    const CHILD: &str = "PILVORA_ONLYOFFICE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "onlyoffice_truncate_publishes_complete_saves_before_close",
            ])
            .env(CHILD, "1")
            .status()?;
        ensure!(status.success(), "isolated OnlyOffice test failed");
        return Ok(());
    }
    for (name, part) in [
        ("test.docx", "word/document.xml"),
        ("test.xlsx", "xl/workbook.xml"),
        ("test.pptx", "ppt/presentation.xml"),
    ] {
        check_open_save(name, part)?;
    }
    Ok(())
}

fn check_open_save(name: &str, part: &str) -> Result<()> {
    let path = format!("/{name}");
    let package = |text| fixture::package(part, text, "ONLYOFFICE/10");
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote").join(name);
    let original = package("original document")?;
    fs::write(&remote, &original)?;
    let _session = start_cached(root)?;
    let doc = root.join("mnt").join(name);
    let writer = OpenOptions::new().read(true).write(true).open(&doc)?;
    fs::write(root.join(format!("mnt/.~lock.{name}#")), b"editor")?;
    let first = package("first")?;
    writer.write_all_at(&first[..25], 0)?;
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(fs::read(&remote)?, original);
    // Keep status and Sync Now in-process until the writer closes: exec
    // could otherwise flush its inherited descriptor and mask a missed save.
    let state = root.join("state/profiles/default");
    let document_state = || -> Result<Option<String>> {
        Ok(pilvora::cache::Cache::live_report(&state)?
            .files
            .into_iter()
            .find(|e| e.path == path)
            .map(|e| e.state))
    };
    let wait_for_upload = |expected: &[u8]| -> Result<()> {
        let start = Instant::now();
        while let Some(pending) = document_state()? {
            ensure!(
                start.elapsed() < Duration::from_secs(8),
                "{name} still {pending}"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(fs::read(&remote)?, expected);
        Ok(())
    };
    assert_eq!(document_state()?.as_deref(), Some("editing"));
    writer.write_all_at(&first[25..], 25)?;
    writer.set_len(first.len() as u64)?;
    assert_eq!(document_state()?.as_deref(), Some("queued"));
    wait_for_upload(&first)?;
    let second = package("second save")?;
    writer.write_all_at(&second, 0)?;
    writer.set_len(second.len() as u64)?;
    assert_eq!(document_state()?.as_deref(), Some("queued"));
    assert_eq!(pilvora::sync_now(&state)?, 1);
    wait_for_upload(&second)?;
    // Keep the original editor handle across conflict resolution and a
    // subsequent save. No close or explicit flush should be necessary.
    use pilvora::conflict_protocol::{Choice, Reply, Request, send};
    fs::write(&remote, b"changed online")?;
    writer.write_all_at(&first, 0)?;
    writer.set_len(first.len() as u64)?;
    pilvora::sync_now(&state)?;
    let start = Instant::now();
    while document_state()?.as_deref() != Some("conflict") {
        ensure!(start.elapsed() < Duration::from_secs(8), "No conflict");
        std::thread::sleep(Duration::from_millis(30));
    }
    let Reply::Review { files, .. } = send(&state, &Request::Review)? else {
        anyhow::bail!("No conflict review");
    };
    assert_eq!(files.len(), 1);
    assert!(files[0].local_modified.is_some());
    assert!(files[0].online_modified.is_some());
    let request = Request::Apply {
        tickets: files.into_iter().map(|f| f.ticket).collect(),
        choice: Choice::Overwrite,
    };
    assert!(matches!(
        send(&state, &request)?,
        Reply::Applied {
            queued: 1,
            skipped: 0
        }
    ));
    wait_for_upload(&first)?;
    writer.write_all_at(&second, 0)?;
    writer.set_len(second.len() as u64)?;
    pilvora::sync_now(&state)?;
    wait_for_upload(&second)?;
    drop(writer);
    Ok(())
}

fn write_back_fixture() -> Result<tempfile::TempDir> {
    let tmp = tempfile::tempdir()?;
    fs::create_dir(tmp.path().join("mnt"))?;
    fs::create_dir(tmp.path().join("remote"))?;
    fs::write(tmp.path().join("remote/notes"), b"before")?;
    Ok(tmp)
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn adaptive_writer_keeps_local_fsync_and_flushes_on_close() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let _session = start_cached(root)?;
    let doc = root.join("mnt/notes");
    let remote = root.join("remote/notes");
    let writer = OpenOptions::new().write(true).truncate(true).open(&doc)?;
    let wait_for = |expected: &[u8]| -> Result<()> {
        let start = Instant::now();
        while fs::read(&remote)? != expected {
            ensure!(start.elapsed() < Duration::from_secs(8), "upload timed out");
            std::thread::sleep(Duration::from_millis(30));
        }
        Ok(())
    };
    writer.write_all_at(b"first", 0)?;
    writer.sync_all()?;
    wait_for(b"first")?;
    writer.write_all_at(b"other", 0)?;
    writer.sync_all()?;
    assert_eq!(fs::read(&doc)?, b"other");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(fs::read(&remote)?, b"first");
    drop(writer);
    wait_for(b"other")
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn adaptive_editor_saves_flush_on_request_and_lock_removal() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let _session = start_cached(root)?;
    let doc = root.join("mnt/notes");
    let lock = root.join("mnt/.~lock.notes#");
    let remote = root.join("remote/notes");
    let wait_for = |expected: &[u8]| -> Result<()> {
        let start = Instant::now();
        while fs::read(&remote)? != expected {
            ensure!(start.elapsed() < Duration::from_secs(8), "upload timed out");
            std::thread::sleep(Duration::from_millis(30));
        }
        Ok(())
    };
    let save = |bytes: &[u8]| -> Result<()> {
        fs::remove_file(&lock)?;
        File::create_new(&lock)?.write_all(b"editor")?;
        let temp = root.join("mnt/temp");
        fs::write(&temp, bytes)?;
        fs::rename(temp, &doc)?;
        assert_eq!(fs::read(&doc)?, bytes);
        Ok(())
    };
    fs::write(&lock, b"editor")?;
    save(b"first")?;
    wait_for(b"first")?;
    save(b"second")?;
    save(b"latest")?;
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(fs::read(&remote)?, b"first");
    let cmd = client(root)
        .arg("--state")
        .arg(root.join("state"))
        .arg("sync-now")
        .output()?;
    assert!(
        cmd.status.success(),
        "{}",
        String::from_utf8_lossy(&cmd.stderr)
    );
    wait_for(b"latest")?;
    save(b"final")?;
    fs::remove_file(&lock)?;
    wait_for(b"final")?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn writer_temp_stays_local_across_slow_save_and_rename() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let temp = "lu12345678abc12.tmp";
    let local = root.join("mnt").join(temp);
    let remote = root.join("remote").join(temp);
    {
        let _session = start_cached(root)?;
        File::create_new(&local)?;
        std::thread::sleep(Duration::from_secs(3));
        assert!(!remote.try_exists()?);
        fs::write(&local, b"latest edit")?;
        std::thread::sleep(Duration::from_secs(3));
        assert!(!remote.try_exists()?);
        fs::rename(&local, root.join("mnt/notes"))?;
        assert_eq!(fs::read(root.join("mnt/notes"))?, b"latest edit");
    }
    assert!(!remote.try_exists()?);
    assert_eq!(fs::read(root.join("remote/notes"))?, b"latest edit");
    let events = fs::read_to_string(root.join("events.log"))?;
    assert!(events.contains("write-back retargeted"));
    assert_eq!(events.matches("upload committed").count(), 1);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn calc_lock_recreation_syncs_then_releases_with_workers_running() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let name = ".~lock.copy.xlsx#";
    let lock = root.join("mnt").join(name);
    let remote = root.join("remote").join(name);
    fs::write(&remote, b"original")?;
    let _session = start_cached(root)?;
    fs::remove_file(&lock)?;
    File::create_new(&lock)?.write_all(b"replacement")?;
    let start = Instant::now();
    while fs::read(&remote)? != b"replacement" {
        ensure!(
            start.elapsed() < Duration::from_secs(10),
            "lock upload timed out"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    // Calc saves repeatedly. The existing lock stays visible even after
    // the normal upload delay, and closing cancels the whole batch.
    for i in 0..10 {
        fs::remove_file(&lock)?;
        File::create_new(&lock)?.write_all(&[i])?;
        assert_eq!(fs::read(&lock)?, [i]);
    }
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(fs::read(&remote)?, b"replacement");
    fs::remove_file(&lock)?;
    let start = Instant::now();
    while remote.try_exists()? {
        ensure!(
            start.elapsed() < Duration::from_secs(10),
            "lock removal timed out"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        fs::read_to_string(root.join("events.log"))?
            .matches("upload committed")
            .count(),
        1
    );
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn calc_lock_recreation_commits_offline_and_respects_remote_changes() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let mount = root.join("mnt");
    let name = ".~lock.copy.xlsx#";
    let lock = mount.join(name);
    let remote = root.join("remote").join(name);
    fs::write(&remote, b"original")?;
    fs::write(root.join("remote/ordinary"), b"data")?;
    assert!(
        client(root)
            .arg("--state")
            .arg(root.join("state"))
            .args(["cache", "pin", "/.~lock.copy.xlsx#", "--local"])
            .arg(root.join("remote"))
            .status()?
            .success()
    );
    {
        let _session = start_cached(root)?;
        assert_eq!(fs::read(&lock)?, b"original");
    }
    for pass in 0..2 {
        let mut cmd = client(root);
        cmd.arg("--state")
            .arg(root.join("state"))
            .arg("mount")
            .arg(&mount)
            .args(["--offline", "--write", "--write-back"]);
        let _session = start_command(cmd, mount.clone())?;
        if pass == 0 {
            fs::remove_file(mount.join("ordinary"))?;
            assert!(File::create_new(mount.join("ordinary")).is_err());
            let original = File::open(&lock)?;
            fs::remove_file(&lock)?;
            File::create_new(&lock)?.write_all(b"first")?;
            let mut initial = [0; 8];
            original.read_exact_at(&mut initial, 0)?;
            assert_eq!(&initial, b"original");
            let reader = File::open(&lock)?;
            fs::remove_file(&lock)?;
            assert!(!lock.try_exists()?);
            File::create_new(&lock)?.write_all(b"replacement")?;
            assert!(File::create_new(&lock).is_err());
            let mut previous = [0; 5];
            reader.read_exact_at(&mut previous, 0)?;
            assert_eq!(&previous, b"first");
        }
        assert_eq!(fs::read(&lock)?, b"replacement");
        assert_eq!(fs::read(&remote)?, b"original");
    }
    fs::write(&remote, b"another editor")?;
    drop(start_cached(root)?);
    assert_eq!(fs::read(remote)?, b"another editor");
    assert!(status(root)?.contains("conflict"));
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn queued_timestamp_survives_offline_remount() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let mount = root.join("mnt");
    let file = mount.join("offline");
    let stamp = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_001);
    drop(start_cached(root)?);
    for create in [true, false] {
        let mut cmd = client(root);
        cmd.arg("--state")
            .arg(root.join("state"))
            .arg("mount")
            .arg(&mount)
            .args(["--offline", "--write", "--write-back"]);
        let _session = start_command(cmd, mount.clone())?;
        if create {
            fs::write(&file, b"offline")?;
            File::open(&file)?.set_modified(stamp)?;
        }
        assert_eq!(file.metadata()?.modified()?, stamp);
        assert!(!root.join("remote/offline").exists());
    }
    drop(start_cached(root)?);
    assert_eq!(root.join("remote/offline").metadata()?.modified()?, stamp);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn timestamp_changes_follow_versions_and_reject_replacements() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote/notes");
    let path = root.join("mnt/notes");
    let _mount = start_with_ttl(root, true, "60")?;
    let stamp = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_001);
    let mut file = OpenOptions::new().write(true).open(&path)?;
    file.set_modified(stamp)?;
    assert_eq!(remote.metadata()?.modified()?, stamp);
    // The edit must use the version returned by the timestamp update.
    file.write_all(b"after!")?;
    file.sync_all()?;
    assert_eq!(fs::read(&remote)?, b"after!");
    fs::rename(&remote, root.join("remote/old"))?;
    fs::write(&remote, b"replacement")?;
    let before = remote.metadata()?.modified()?;
    assert!(file.set_modified(stamp).is_err());
    assert_eq!(remote.metadata()?.modified()?, before);
    assert_eq!(fs::read(&remote)?, b"replacement");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and gio"]
fn copies_and_moves_preserve_modified_times_across_remount() -> Result<()> {
    let stamp = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_001);
    for queued in [true, false] {
        let tmp = write_back_fixture()?;
        let root = tmp.path();
        let mount = root.join("mnt");
        let remote = root.join("remote");
        let source = root.join("source");
        fs::write(&source, b"original")?;
        File::open(&source)?.set_modified(stamp)?;
        fs::write(remote.join("before"), b"old")?;
        File::open(remote.join("before"))?.set_modified(stamp)?;
        let names = ["copied", "moved", "renamed", "preserved", "empty"];
        {
            let _mount = start_config(root, true, "60", queued)?;
            fs::rename(mount.join("before"), mount.join("renamed"))?;
            assert!(
                Command::new("cp")
                    .arg("--preserve=timestamps")
                    .arg(&source)
                    .arg(mount.join("preserved"))
                    .status()?
                    .success()
            );
            for (action, name) in [("copy", "copied"), ("move", "moved")] {
                assert!(
                    Command::new("gio")
                        .env("GIO_USE_VFS", "local")
                        .arg(action)
                        .arg(&source)
                        .arg(mount.join(name))
                        .status()?
                        .success()
                );
            }
            fs::write(mount.join("empty"), b"")?;
            File::open(mount.join("empty"))?.set_modified(stamp)?;
            for name in names {
                assert_eq!(
                    mount.join(name).metadata()?.modified()?,
                    stamp,
                    "{name}, queued={queued}"
                );
            }
        }
        let _mount = start(root, false)?;
        for name in names {
            assert_eq!(
                remote.join(name).metadata()?.modified()?,
                stamp,
                "{name}, queued={queued}"
            );
            assert_eq!(
                mount.join(name).metadata()?.modified()?,
                stamp,
                "{name}, queued={queued}"
            );
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn offline_deletes_survive_remount_and_sync_checks_for_new_children() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let mount = root.join("mnt");
    fs::create_dir(remote.join("tree"))?;
    fs::write(remote.join("tree/old"), "old")?;
    {
        let _session = start_cached(root)?;
        assert_eq!(fs::read_dir(mount.join("tree"))?.count(), 1);
    }
    let cli = || {
        let mut cmd = client(root);
        cmd.arg("--state").arg(root.join("state"));
        cmd
    };
    for first in [true, false] {
        let mut cmd = cli();
        cmd.arg("mount")
            .arg(&mount)
            .args(["--offline", "--write", "--write-back"]);
        let _session = start_command(cmd, mount.clone())?;
        if first {
            fs::remove_dir_all(mount.join("tree"))?;
        }
        assert!(!mount.join("tree").try_exists()?);
        assert!(remote.join("tree/old").exists());
        assert!(status(root)?.contains("delete-folder-queued"));
    }
    fs::write(remote.join("tree/late"), "new")?;
    assert!(
        !cli()
            .args(["sync", "--local"])
            .arg(&remote)
            .status()?
            .success()
    );
    assert!(!remote.join("tree/old").try_exists()?);
    assert_eq!(fs::read(remote.join("tree/late"))?, b"new");
    assert!(status(root)?.contains("delete-cancelled"));
    let _session = start_cached(root)?;
    assert_eq!(fs::read(mount.join("tree/late"))?, b"new");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn rmdir_rechecks_a_replaced_folder_without_invalidating_its_children_inline() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let mount = root.join("mnt");
    fs::create_dir(remote.join("tree"))?;
    fs::write(remote.join("tree/old"), "old")?;
    let mut cmd = client(root);
    cmd.arg("--state")
        .arg(root.join("state"))
        .arg("mount")
        .arg(&mount)
        .arg("--local")
        .arg(&remote)
        .args([
            "--write",
            "--write-back",
            "--ttl",
            "1",
            "--delta-interval",
            "0",
        ]);
    let _session = start_command(cmd, mount.clone())?;
    let tree = mount.join("tree");
    assert!(tree.join("old").try_exists()?);
    // Keep a registered child inode, but detach this directory's snapshot
    // by observing a different folder ID at the same path from the parent.
    fs::rename(remote.join("tree"), root.join("prior"))?;
    fs::create_dir(remote.join("tree"))?;
    fs::write(remote.join("tree/new"), "new")?;
    fs::write(remote.join("fresh"), "trigger")?;
    std::thread::sleep(Duration::from_millis(1100));
    assert!(mount.join("fresh").try_exists()?);
    let (tx, rx) = std::sync::mpsc::channel();
    let target = tree.clone();
    std::thread::spawn(move || {
        let _ = tx.send(fs::remove_dir(target));
    });
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5))?
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOTEMPTY)
    );
    assert_eq!(fs::read(tree.join("new"))?, b"new");
    assert!(!tree.join("old").try_exists()?);
    assert_eq!(fs::read(mount.join("notes"))?, b"before");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn queued_tree_removal_is_immediate_child_first_and_restores_conflicts() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let mount = root.join("mnt");
    for path in ["success", "late", "changed"] {
        fs::create_dir_all(remote.join(path).join("inner"))?;
        fs::write(remote.join(path).join("inner/file"), "original")?;
    }
    {
        let _session = start_cached(root)?;
        assert_eq!(
            fs::remove_dir(mount.join("late"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENOTEMPTY)
        );
        for path in ["success", "late", "changed"] {
            fs::remove_dir_all(mount.join(path))?;
            assert!(!mount.join(path).try_exists()?);
            assert!(fs::create_dir(mount.join(path)).is_err());
            assert!(remote.join(path).join("inner/file").exists());
        }
        assert_eq!(fs::read_dir(&mount)?.count(), 1);
        let queued = status(root)?;
        assert!(
            queued.contains("3 unsynced file(s), 6 unsynced folder(s)"),
            "{queued}"
        );
        assert!(queued.contains("delete-folder-queued") && queued.contains("delete-file-queued"));
        fs::write(remote.join("late/inner/new"), "late arrival")?;
        fs::write(remote.join("changed/inner/file"), "other device")?;
        let start = Instant::now();
        while !status(root)?.contains("0 unsynced file(s)")
            || status(root)?.contains("unsynced folder(s)")
        {
            ensure!(
                start.elapsed() < Duration::from_secs(10),
                "Stuck delete queue: {}",
                status(root)?
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(fs::read(mount.join("late/inner/new"))?, b"late arrival");
        assert!(!mount.join("late/inner/file").try_exists()?);
        assert_eq!(fs::read(mount.join("changed/inner/file"))?, b"other device");
        assert!(!mount.join("success").try_exists()?);
        assert!(!remote.join("success").exists());
        let report = status(root)?;
        assert!(
            report.contains("no longer empty") && report.contains("changed online"),
            "{report}"
        );
    }
    let _session = start_cached(root)?;
    assert!(!mount.join("success").try_exists()?);
    assert!(mount.join("late/inner/new").exists());
    Ok(())
}

fn desktop(mount: &Path, purpose: &str, request: serde_json::Value) -> Result<serde_json::Value> {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixStream},
    };
    let dev = mount.metadata()?.dev();
    let addr = SocketAddr::from_abstract_name(format!(
        "pilvora.{purpose}.v1.{}.{}:{}",
        rustix::process::getuid().as_raw(),
        libc::major(dev),
        libc::minor(dev)
    ))?;
    let mut stream = UnixStream::connect_addr(&addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    serde_json::to_writer(&mut stream, &request)?;
    stream.shutdown(std::net::Shutdown::Write)?;
    Ok(serde_json::from_reader(stream)?)
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and python3"]
fn selected_search_exclusions_survive_remount_without_pinning() -> Result<()> {
    use serde_json::json;
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let remote = root.join("remote");
    fs::create_dir_all(remote.join("docs/sub"))?;
    fs::create_dir(remote.join("docs2"))?;
    fs::write(remote.join("docs/sub/file"), "not pinned")?;
    fs::write(remote.join("docs/keep"), "pinned content")?;
    fake_search_helper(root)?;
    let mount = |flag| {
        let mut cmd = client(root);
        cmd.env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .arg("--state")
            .arg(root.join("state"))
            .arg("mount")
            .arg(&m)
            .arg("--local")
            .arg(&remote)
            .arg(flag);
        start_command(cmd, m.clone())
    };
    let wait = |entry: &str, present| -> Result<()> {
        let start = Instant::now();
        while root.join(entry).try_exists()? != present {
            ensure!(
                start.elapsed() < Duration::from_secs(3),
                "Baloo update timed out"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    };
    let action = |op: &str, path: &str| desktop(&m, "actions", json!([op, [path]]));
    let status = |path: &str| desktop(&m, "status", json!([path, null, true]));
    {
        let _session = mount("--index-selected")?;
        assert!(!m.join(".trackerignore").try_exists()?);
        assert!(m.join("docs/sub").is_dir());
        assert_eq!(action("pin", "/docs/keep")?["done"], 1);
        assert_eq!(action("excludeindex", "/notes")?["done"], 0);
        assert!(action("excludeindex", "/../outside").is_err());
        assert_eq!(action("excludeindex", "/docs/sub")?["done"], 1);
        wait("child", true)?;
        assert!(m.join("docs/sub/.trackerignore").is_file());
        let view = desktop(&m, "status", json!(["/", null, true, ["docs"]]))?;
        assert!(
            view[2]["search_folders"]
                .as_array()
                .unwrap()
                .contains(&json!("docs"))
        );
        assert!(
            !view[2]["search_folders"]
                .as_array()
                .unwrap()
                .contains(&json!("notes"))
        );
        let target = &view[2]["targets"]["docs"];
        fs::write(root.join("busy"), "reject next update")?;
        assert_eq!(
            desktop(&m, "actions", json!(["excludeindex", ["/docs"], [target]]))?["done"],
            1
        );
        wait("parent", true)?;
        assert!(root.join("child").exists());
        assert_eq!(status("/")?[2]["search_exclusions"], json!(["docs"]));
        assert_eq!(status("/docs")?[2]["search_inherited"], true);
        assert_eq!(status("/docs2")?[2]["search_inherited"], false);
        assert_eq!(status("/docs")?[2]["pins"], json!(["keep"]));
        assert!(m.join("docs/.trackerignore").is_file());
        assert!(!m.join("docs2/.trackerignore").try_exists()?);
    }
    assert!(!root.join("parent").exists() && !root.join("child").exists());
    {
        let _session = mount("--allow-indexing")?;
        assert!(status("/")?[2].get("search_exclusions").is_none());
        assert!(!m.join("docs/.trackerignore").try_exists()?);
        assert_eq!(action("removeexclusion", "/docs")?["done"], 0);
    }
    {
        fs::write(root.join("check-replay"), "")?;
        let _session = mount("--index-selected")?;
        assert!(!root.join("check-replay").exists());
        wait("child", true)?;
        wait("parent", true)?;
        fs::write(root.join("crash"), "")?;
        assert_eq!(action("removeexclusion", "/docs")?["done"], 1);
        wait("parent", false)?;
        wait("crash", false)?;
        assert!(!m.join("docs/.trackerignore").try_exists()?);
        assert!(m.join("docs/sub/.trackerignore").is_file());
        assert_eq!(action("removeexclusion", "/docs/sub")?["done"], 1);
        wait("child", false)?;
        let hints = &status("/docs")?[2];
        assert_eq!(hints["pins"], json!(["keep"]));
        assert_eq!(hints["retry_pins"], json!([]));
        assert_eq!(fs::read_to_string(m.join("docs/keep"))?, "pinned content");
    }
    assert!(!remote.join("docs/.trackerignore").exists());
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and python3"]
fn search_shutdown_does_not_wait_per_folder_for_a_stuck_helper() -> Result<()> {
    use serde_json::json;
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let remote = root.join("remote");
    let tool = root.join("pilvora-baloo");
    fs::write(
        &tool,
        "#!/usr/bin/python3\nimport sys,time\nsys.stdin.readline()\ntime.sleep(30)\n",
    )?;
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700))?;
    for i in 0..12 {
        fs::create_dir(remote.join(format!("folder{i}")))?;
    }
    let mut cmd = client(root);
    cmd.env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .arg("mount")
        .arg(&m)
        .arg("--local")
        .arg(&remote)
        .arg("--index-selected");
    let session = start_command(cmd, m.clone())?;
    for i in 0..12 {
        let request = json!(["excludeindex", [format!("/folder{i}")]]);
        assert_eq!(desktop(&m, "actions", request)?["done"], 1);
    }
    let start = Instant::now();
    drop(session);
    assert!(start.elapsed() < Duration::from_secs(7));
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn desktop_free_requires_current_online_version_and_protects_open_files_and_pins() -> Result<()> {
    use serde_json::json;
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let m = root.join("mnt");
    fs::create_dir_all(remote.join("a_%/nested"))?;
    for name in ["same", "gone", "changed", "open", "nested/pin"] {
        fs::write(remote.join("a_%").join(name), "data")?;
    }
    fs::write(remote.join("a_%more"), "other")?;
    let action = |op: &str, path: &str| desktop(&m, "actions", json!([op, [path]]));
    let badges = |path: &str| desktop(&m, "status", json!([path, null, true]));
    {
        let _session = start_with_ttl(root, false, "3600")?;
        for name in ["same", "gone", "changed", "open"] {
            assert_eq!(fs::read(m.join("a_%").join(name))?, b"data");
        }
        assert_eq!(fs::read(m.join("a_%more"))?, b"other");
        assert_eq!(action("pin", "/a_%/nested")?["done"], 1);
        assert_eq!(badges("/a_%")?[2]["pins"], json!(["nested"]));
        assert_eq!(badges("/a_%/nested")?[1]["pin"], "pinned");
        assert_eq!(badges("/a_%/nested")?[2]["inherited"], true);
        let held = File::open(m.join("a_%/open"))?;
        fs::remove_file(remote.join("a_%/gone"))?;
        fs::write(remote.join("a_%/changed"), "new version")?;
        assert!(desktop(&m, "actions", json!(["free", ["/a_%", "/../other"]])).is_err());
        assert!(desktop(&m, "status", json!(["free", ["/a_%"]])).is_err());
        let result = action("free", "/a_%")?;
        assert_eq!(result, json!({"done":1,"skipped":4,"bytes":4,"url":null}));
        let view = badges("/a_%")?;
        assert_eq!(view[1]["same"], "online");
        for name in ["changed", "gone", "open"] {
            assert_eq!(view[1][name], "cached");
        }
        assert_eq!(badges("/")?[1]["a_%more"], "cached");
        drop(held);
        fs::rename(remote.join("a_%"), remote.join("missing"))?;
        assert_eq!(action("free", "/a_%")?["done"], 0);
        assert_eq!(badges("/a_%")?[1]["open"], "cached");
        fs::rename(remote.join("missing"), remote.join("a_%"))?;
    }
    {
        let mut cmd = client(root);
        cmd.arg("--state")
            .arg(root.join("state"))
            .arg("mount")
            .arg(&m)
            .arg("--offline");
        let _session = start_command(cmd, m.clone())?;
        assert_eq!(action("free", "/a_%/open")?["done"], 0);
        assert_eq!(fs::read(m.join("a_%/gone"))?, b"data");
        assert_eq!(fs::read(m.join("a_%/changed"))?, b"data");
        assert_eq!(fs::read(m.join("a_%/nested/pin"))?, b"data");
        assert!(fs::read(m.join("a_%/same")).is_err());
    }
    let _session = start_with_ttl(root, true, "3600")?;
    assert_eq!(action("unpin", "/a_%/nested")?["done"], 1);
    assert_eq!(action("free", "/a_%/nested")?["bytes"], 4);
    assert_eq!(fs::read(remote.join("a_%/nested/pin"))?, b"data");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn desktop_free_skips_queued_edits_until_upload_is_confirmed() -> Result<()> {
    use serde_json::json;
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let mut cmd = client(root);
    cmd.arg("--state")
        .arg(root.join("state"))
        .arg("mount")
        .arg(&m)
        .arg("--local")
        .arg(root.join("remote"))
        .args(["--write", "--write-back", "--ttl", "60"]);
    let _session = start_command(cmd, m.clone())?;
    let free = || desktop(&m, "actions", json!(["free", ["/notes"]]));
    fs::write(m.join("notes"), "edited")?;
    assert_eq!(free()?["skipped"], 1);
    assert_eq!(fs::read(m.join("notes"))?, b"edited");
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(fs::read(root.join("remote/notes"))?, b"edited");
    assert_eq!(free()?["bytes"], 6);
    assert_eq!(
        desktop(&m, "status", json!(["/", null]))?[1]["notes"],
        "online"
    );
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn rename_rejects_case_collisions_before_dispatch() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let m = root.join("mnt");
    fs::write(remote.join("Hello.md"), b"existing")?;
    fs::create_dir(remote.join("other"))?;
    fs::write(remote.join("other/hello.md"), b"elsewhere")?;
    let _session = start_cached(root)?;
    let reject = |from: &str, to: &str| {
        let err = fs::rename(m.join(from), m.join(to)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST));
    };
    reject("other/hello.md", "hello.md");
    fs::write(m.join("Untitled.md"), b"new")?;
    reject("Untitled.md", "hello.md");
    reject("notes", "UNTITLED.md");
    fs::rename(m.join("notes"), m.join("Title.md"))?;
    reject("Title.md", "hello.md");
    reject("Untitled.md", "title.md");
    assert_eq!(fs::read(m.join("Title.md"))?, b"before");
    assert_eq!(fs::read(m.join("Untitled.md"))?, b"new");
    fs::rename(m.join("Hello.md"), m.join("hello.md"))?;
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(fs::read(remote.join("hello.md"))?, b"existing");
    assert!(!remote.join("Hello.md").try_exists()?);
    assert_eq!(fs::read(remote.join("other/hello.md"))?, b"elsewhere");
    assert_eq!(fs::read(remote.join("Title.md"))?, b"before");
    assert_eq!(fs::read(remote.join("Untitled.md"))?, b"new");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn rapid_titles_follow_one_inode_and_save_at_the_final_name() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let m = root.join("mnt");
    let _session = start_config(root, true, "0", true)?;
    let first = m.join("Untitled.md");
    fs::write(&first, b"before")?;
    let ino = first.metadata()?.ino();
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(fs::read(remote.join("Untitled.md"))?, b"before");
    let partial = m.join("TV sh.md");
    let title = m.join("TV shows.md");
    let reader = File::open(&first)?;
    assert_eq!(reader.metadata()?.ino(), ino);
    fs::rename(&first, &partial)?;
    // A new remote sibling proves this listing came from the backend,
    // which still has Untitled.md while the rename is queued.
    fs::write(remote.join("sibling.md"), b"other device")?;
    let names = fs::read_dir(&m)?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert!(names.iter().any(|name| name == "sibling.md"));
    assert!(names.iter().any(|name| name == "TV sh.md"));
    assert!(!names.iter().any(|name| name == "Untitled.md"));
    fs::rename(&partial, &title)?;
    assert_eq!(title.metadata()?.ino(), ino);
    assert!(!first.try_exists()? && !partial.try_exists()?);
    assert_eq!(fs::read(&title)?, b"before");
    assert_eq!(fs::read(remote.join("Untitled.md"))?, b"before");
    assert!(!remote.join("TV sh.md").try_exists()?);
    drop(reader);
    fs::write(&title, b"after")?;
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(fs::read(remote.join("TV shows.md"))?, b"after");
    assert!(!remote.join("Untitled.md").try_exists()?);
    assert!(!remote.join("TV sh.md").try_exists()?);
    assert!(!first.try_exists()? && !partial.try_exists()?);
    assert_eq!(title.metadata()?.ino(), ino);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn queued_rename_protects_an_unseen_destination() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let m = root.join("mnt");
    let _session = start_cached(root)?;
    fs::rename(m.join("notes"), m.join("title"))?;
    fs::write(remote.join("title"), b"other device")?;
    wait_status(root, "move-conflict", 1)?;
    assert_eq!(fs::read(m.join("title"))?, b"before");
    assert_eq!(fs::read(remote.join("notes"))?, b"before");
    assert_eq!(fs::read(remote.join("title"))?, b"other device");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn move_into_new_folder_queues_and_preserves_unseen_files() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let m = root.join("mnt");
    let _session = start_cached(root)?;
    let notes = m.join("notes");
    let ino = notes.metadata()?.ino();
    fs::create_dir_all(m.join("new/inner"))?;
    fs::rename(&notes, m.join("new/inner/notes"))?;
    assert!(!notes.exists());
    assert_eq!(m.join("new/inner/notes").metadata()?.ino(), ino);
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(fs::read(remote.join("new/inner/notes"))?, b"before");
    let entries = fs::read_dir(&m)?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(entries.len(), 1);
    assert!(entries[0].file_type()?.is_dir());

    // Another device populated a destination after our last listing.
    // Even plain rename must not overwrite a child we only discover on merge.
    fs::create_dir(remote.join("merge"))?;
    fs::write(remote.join("merge/notes"), b"theirs")?;
    fs::create_dir(m.join("merge"))?;
    fs::rename(m.join("new/inner/notes"), m.join("merge/notes"))?;
    wait_status(root, "move-conflict", 1)?;
    assert_eq!(fs::read(m.join("merge/notes"))?, b"before");
    assert_eq!(fs::read(remote.join("merge/notes"))?, b"theirs");
    assert_eq!(fs::read(remote.join("new/inner/notes"))?, b"before");
    assert!(!m.join("new/inner/notes").exists());
    assert_eq!(
        fs::read_dir(root.join("state/profiles/default/files"))?.count(),
        1
    );
    let result = client(root)
        .arg("--state")
        .arg(root.join("state"))
        .args(["resolve", "/merge/notes", "--keep-both"])
        .output()?;
    ensure!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(fs::read(m.join("merge/notes"))?, b"theirs");
    assert_eq!(fs::read(m.join("merge/notes (2)"))?, b"before");
    assert!(!remote.join("new/inner/notes").exists());
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn review_is_scoped_to_current_conflicts_and_overwrite_checks_the_reviewed_version() -> Result<()> {
    use pilvora::conflict_protocol::{Choice, Reply, Request, send};
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let m = root.join("mnt");
    let state = root.join("state/profiles/default");
    fs::create_dir(remote.join("to"))?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(remote.join(name), "ours")?;
    }
    let _session = start_cached(root)?;
    assert_eq!(fs::read_dir(m.join("to"))?.count(), 0);
    let collide = |name: &str| -> Result<()> {
        fs::write(remote.join("to").join(name), "theirs")?;
        fs::rename(m.join(name), m.join("to").join(name))?;
        Ok(())
    };
    collide("a.txt")?;
    collide("b.txt")?;
    wait_status(root, "move-conflict", 2)?;
    let selected =
        |path: &str| desktop(&m, "review", serde_json::json!({"ReviewSelection":[path]}));
    assert_eq!(
        selected("/to/a.txt")?["Review"]["files"][0]["path"],
        "/to/a.txt"
    );
    assert_eq!(
        selected("/to/a.txt")?["Review"]["files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        selected("/to")?["Review"]["files"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(selected("/t")?["Review"]["files"], serde_json::json!([]));
    assert_eq!(selected("/../to")?, "Failed");
    assert_eq!(
        desktop(&m, "actions", serde_json::json!(["free", ["/to"]]))?["done"],
        0
    );
    let review = || -> Result<_> {
        let Reply::Review { files, manual: 0 } = send(&state, &Request::Review)? else {
            anyhow::bail!("Missing review")
        };
        Ok(files)
    };
    let files = review()?;
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|file| file.overwrite_size == Some(6)));
    assert!(files.iter().all(|file| !file.can_overwrite_local));
    assert!(matches!(
        send(
            &state,
            &Request::Apply {
                tickets: files.into_iter().map(|file| file.ticket).collect(),
                choice: Choice::OverwriteLocal,
            }
        )?,
        Reply::Restored {
            restored: 0,
            skipped: 2
        }
    ));
    let files = review()?;
    fs::write(remote.join("to/b.txt"), "newer")?;
    collide("c.txt")?;
    wait_status(root, "move-conflict", 3)?;
    let request = Request::Apply {
        tickets: files.into_iter().map(|file| file.ticket).collect(),
        choice: Choice::Overwrite,
    };
    assert!(matches!(
        send(&state, &request)?,
        Reply::Applied {
            queued: 2,
            skipped: 0
        }
    ));
    assert!(matches!(
        send(&state, &request)?,
        Reply::Applied {
            queued: 0,
            skipped: 2
        }
    ));
    wait_status(root, "move-conflict", 2)?;
    assert_eq!(fs::read(remote.join("to/a.txt"))?, b"ours");
    assert!(!remote.join("a.txt").exists());
    assert_eq!(fs::read(remote.join("to/b.txt"))?, b"newer");
    assert_eq!(fs::read(remote.join("to/c.txt"))?, b"theirs");
    fs::write(remote.join("to/b (2).txt"), "third")?;
    let files = review()?;
    assert_eq!(files.len(), 2);
    assert!(files.iter().any(|f| f.alternative == "/to/b (3).txt"));
    let request = Request::Apply {
        tickets: files.into_iter().map(|file| file.ticket).collect(),
        choice: Choice::KeepBoth,
    };
    assert!(matches!(
        send(&state, &request)?,
        Reply::Applied {
            queued: 2,
            skipped: 0
        }
    ));
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(fs::read(remote.join("to/b (3).txt"))?, b"ours");
    assert_eq!(fs::read(remote.join("to/c (2).txt"))?, b"ours");
    assert_eq!(fs::read(remote.join("to/b (2).txt"))?, b"third");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn missing_source_folder_and_busy_file_do_not_block_other_conflicts() -> Result<()> {
    use pilvora::conflict_protocol::{Choice, Reply, Request, send};
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let m = root.join("mnt");
    let state = root.join("state/profiles/default");
    fs::create_dir(remote.join("to"))?;
    fs::create_dir(remote.join("from"))?;
    for name in ["from/lost", "busy", "free"] {
        fs::write(remote.join(name), "ours")?;
    }
    let _session = start_cached(root)?;
    assert_eq!(fs::read_dir(m.join("to"))?.count(), 0);
    for name in ["from/lost", "busy", "free"] {
        let dest = Path::new("to").join(Path::new(name).file_name().unwrap());
        fs::write(remote.join(&dest), "theirs")?;
        fs::rename(m.join(name), m.join(dest))?;
    }
    wait_status(root, "move-conflict", 3)?;
    fs::rename(remote.join("from"), remote.join("elsewhere"))?;
    let Reply::Review { files, manual: 1 } = send(&state, &Request::Review)? else {
        anyhow::bail!("Expected one manual recovery")
    };
    assert_eq!(files.len(), 2);
    let _reader = File::open(m.join("to/busy"))?;
    let request = Request::Apply {
        tickets: files.into_iter().map(|f| f.ticket).collect(),
        choice: Choice::KeepBoth,
    };
    assert!(matches!(
        send(&state, &request)?,
        Reply::Applied {
            queued: 1,
            skipped: 1
        }
    ));
    wait_status(root, "2 unsynced file(s)", 1)?;
    assert_eq!(fs::read(remote.join("to/free (2)"))?, b"ours");
    assert_eq!(fs::read(remote.join("to/free"))?, b"theirs");
    assert_eq!(fs::read(remote.join("to/busy"))?, b"theirs");
    assert_eq!(fs::read(m.join("to/lost"))?, b"ours");
    assert_eq!(fs::read(remote.join("to/lost"))?, b"theirs");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn overwrite_local_rechecks_both_copies_and_never_uploads() -> Result<()> {
    use pilvora::conflict_protocol::{Choice, Reply, Request, send};
    use serde_json::json;
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let state = root.join("state/profiles/default");
    let remote = root.join("remote");
    let m = root.join("mnt");
    let session = start_cached(root)?;
    assert_eq!(
        desktop(&m, "actions", json!(["pin", ["/notes"]]))?["done"],
        1
    );
    for name in ["notes", "busy", "gone", "stale", "other"] {
        fs::write(m.join(name), "unsynced edit")?;
        fs::write(remote.join(name), "online")?;
    }
    wait_status(root, "conflict", 5)?;
    let Reply::Review { files, manual: 0 } = send(
        &state,
        &Request::ReviewSelection(
            ["notes", "busy", "gone", "stale"]
                .map(|n| format!("/{n}"))
                .to_vec(),
        ),
    )?
    else {
        anyhow::bail!("Missing review")
    };
    assert_eq!(files.len(), 4);
    assert!(files.iter().all(|f| f.can_overwrite_local));
    let held = File::open(m.join("busy"))?;
    fs::remove_file(remote.join("gone"))?;
    fs::write(remote.join("stale"), "new version")?;
    let apply = Request::Apply {
        tickets: files.into_iter().map(|f| f.ticket).collect(),
        choice: Choice::OverwriteLocal,
    };
    assert!(matches!(
        send(&state, &apply)?,
        Reply::Restored {
            restored: 1,
            skipped: 3
        }
    ));
    drop(held);
    assert!(matches!(
        send(&state, &apply)?,
        Reply::Restored {
            restored: 0,
            skipped: 4
        }
    ));
    assert_eq!(fs::metadata(m.join("notes"))?.len(), 6);
    assert_eq!(fs::read(m.join("notes"))?, b"online");
    assert_eq!(fs::read(remote.join("notes"))?, b"online");
    assert_eq!(
        desktop(&m, "status", json!(["/", null]))?[1]["notes"],
        "pinned"
    );
    for name in ["busy", "gone", "stale", "other"] {
        assert_eq!(fs::read(m.join(name))?, b"unsynced edit");
    }
    assert!(!remote.join("gone").exists());
    let resolve = |path: &str| {
        client(root)
            .arg("--state")
            .arg(root.join("state"))
            .args(["resolve", path, "--overwrite-local"])
            .output()
    };
    assert!(!resolve("/gone")?.status.success());
    assert!(resolve("/stale")?.status.success());
    assert_eq!(fs::read(m.join("stale"))?, b"new version");
    wait_status(root, "conflict", 3)?;
    drop(session);
    let mut cmd = client(root);
    cmd.arg("--state")
        .arg(root.join("state"))
        .arg("mount")
        .arg(&m)
        .arg("--offline");
    let _offline = start_command(cmd, m.clone())?;
    assert_eq!(fs::read(m.join("notes"))?, b"online");
    assert_eq!(fs::read(m.join("gone"))?, b"unsynced edit");
    assert!(!fs::read_to_string(root.join("events.log"))?.contains("upload committed"));
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn resolving_edit_conflicts_keeps_both_or_overwrites_only_the_selected_file() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let m = root.join("mnt");
    let _session = start_cached(root)?;
    for name in ["one.txt", "two.txt"] {
        fs::write(m.join(name), "local")?;
        fs::write(remote.join(name), "theirs")?;
    }
    wait_status(root, "conflict", 2)?;
    for (name, action) in [("/one.txt", "--keep-both"), ("/two.txt", "--overwrite")] {
        let result = client(root)
            .arg("--state")
            .arg(root.join("state"))
            .args(["resolve", name, action])
            .output()?;
        ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(fs::read(remote.join("one.txt"))?, b"theirs");
    assert_eq!(fs::read(remote.join("one (2).txt"))?, b"local");
    assert_eq!(fs::read(remote.join("two.txt"))?, b"local");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn local_only_trees_survive_policy_changes_and_cache_clear() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let profile = root.join("config/pilvora/profiles/default.toml");
    fs::create_dir_all(profile.parent().unwrap())?;
    let base = "local='~/remote'\nmountpoint='~/mnt'\nmode='write-back'\nstate='~/state'\n";
    fs::write(
        &profile,
        format!("{base}local_only=['target']\nignore_file='~/.gitignore'\n"),
    )?;
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600))?;
    fs::write(root.join(".gitignore"), "/build/\n*.tmp\n")?;
    fs::create_dir_all(root.join("remote/project"))?;
    fs::create_dir_all(root.join("remote/old/target"))?;
    fs::write(root.join("remote/old/target/existing"), "cloud")?;
    let cmd = |args: &[&str]| {
        let mut cmd = client(root);
        cmd.args(args);
        cmd
    };
    let out = cmd(&["preview", "project/target/out", "/build/", "/x.tmp"]).output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout)?,
        "local-only\t\"project/target/out\"\nlocal-only\t\"/build/\"\nOneDrive\t\"/x.tmp\"\n"
    );
    let mount = root.join("mnt");
    let tree = mount.join("project/target");
    {
        let _session = start_command(cmd(&["mount"]), mount.clone())?;
        fs::create_dir_all(tree.join("debug"))?;
        fs::write(tree.join("debug/output"), "test")?;
        fs::rename(tree.join("debug/output"), tree.join("saved"))?;
        let timestamp = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::open(tree.join("saved"))?.set_modified(timestamp)?;
        assert_eq!(tree.join("saved").metadata()?.modified()?, timestamp);
        fs::remove_dir(tree.join("debug"))?;
        assert_eq!(fs::read(tree.join("saved"))?, b"test");
        assert!(
            fs::read_dir(mount.join("project"))?
                .any(|entry| entry.unwrap().file_name() == "target")
        );
        assert_eq!(
            fs::rename(tree.join("saved"), mount.join("leak"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EXDEV)
        );
        assert!(fs::rename(mount.join("project"), mount.join("moved")).is_err());
        assert_eq!(fs::read(mount.join("old/target/existing"))?, b"cloud");
        fs::create_dir(mount.join("build"))?;
        fs::write(mount.join("build/obj"), "local")?;
    }
    assert!(!root.join("remote/project/target").exists());
    assert!(!root.join("remote/build").exists());
    assert!(status(root)?.contains("0 unsynced"));
    fs::write(&profile, base)?;
    assert!(cmd(&["cache", "clear"]).status()?.success());
    {
        let _session = start_command(cmd(&["mount"]), mount.clone())?;
        assert_eq!(fs::read(tree.join("saved"))?, b"test");
        assert_eq!(fs::read(mount.join("build/obj"))?, b"local");
        fs::remove_file(tree.join("saved"))?;
        fs::remove_dir(tree)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn remote_metadata_and_links_stay_within_the_mount_policy() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let target = root.join("remote/notes");
    let stamp = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::open(&target)?.set_modified(stamp)?;
    std::os::unix::fs::symlink(root.join("state"), root.join("remote/link"))?;
    let _session = start_with_ttl(root, true, "60")?;
    let m = root.join("mnt");
    assert!(m.join("link").symlink_metadata().is_err());
    assert!(std::os::unix::fs::symlink(&target, m.join("new")).is_err());
    assert!(fs::hard_link(m.join("notes"), m.join("hard")).is_err());
    let notes = m.join("notes");
    assert_eq!(notes.metadata()?.modified()?, stamp);
    let open = OpenOptions::new().read(true).write(true).open(&notes)?;
    assert_eq!(open.metadata()?.modified()?, stamp);
    assert_eq!(open.metadata()?.mode() & 0o777, 0o600);
    assert!(
        open.set_permissions(fs::Permissions::from_mode(0o755))
            .is_err()
    );
    let updated = stamp + Duration::from_secs(1);
    open.set_modified(updated)?;
    assert_eq!(open.metadata()?.modified()?, updated);
    assert_eq!(target.metadata()?.modified()?, updated);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn pin_offline_edit_reconnect_and_unpin() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    fs::create_dir(remote.join("docs"))?;
    fs::write(remote.join("docs/a"), "before")?;
    let command = || {
        let mut cmd = client(root);
        cmd.arg("--state")
            .arg(root.join("state"))
            .args(["--cache-mib", "0"]);
        cmd
    };
    assert!(
        command()
            .args(["cache", "pin", "/docs", "--local"])
            .arg(&remote)
            .status()?
            .success()
    );
    assert!(command().args(["cache", "clear"]).status()?.success());
    fs::rename(&remote, root.join("hidden"))?;
    let mount = root.join("mnt");
    {
        let mut cmd = command();
        cmd.arg("mount")
            .arg(&mount)
            .args(["--offline", "--write", "--write-back"]);
        let _session = start_command(cmd, mount.clone())?;
        assert_eq!(fs::read(mount.join("docs/a"))?, b"before");
        assert_eq!(
            fs::read(mount.join("notes")).unwrap_err().raw_os_error(),
            Some(libc::ENETDOWN)
        );
        fs::write(mount.join("docs/.save"), "after")?;
        fs::rename(mount.join("docs/.save"), mount.join("docs/a"))?;
        assert!(fs::remove_file(mount.join("docs/a")).is_err());
        assert_eq!(fs::read(mount.join("docs/a"))?, b"after");
    }
    assert!(status(root)?.contains("queued"));
    fs::rename(root.join("hidden"), &remote)?;
    assert_eq!(fs::read(remote.join("docs/a"))?, b"before");
    assert!(
        command()
            .args(["sync", "--local"])
            .arg(&remote)
            .status()?
            .success()
    );
    assert_eq!(fs::read(remote.join("docs/a"))?, b"after");
    assert!(
        command()
            .args(["cache", "unpin", "/docs"])
            .status()?
            .success()
    );
    assert_eq!(
        fs::read_dir(root.join("state/profiles/default/files"))?.count(),
        0
    );
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn offline_folders_merge_safely_and_block_children_on_conflict() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let mount = root.join("mnt");
    let command = |args: &[&str]| {
        let mut cmd = client(root);
        cmd.arg("--state").arg(root.join("state")).args(args);
        cmd
    };
    {
        let _session = start_cached(root)?;
    }
    let offline = || {
        let mut cmd = command(&["mount", "--offline", "--write", "--write-back"]);
        cmd.arg(&mount);
        start_command(cmd, mount.clone())
    };
    {
        let _session = offline()?;
        fs::create_dir_all(mount.join("merge/sub"))?;
        fs::create_dir_all(mount.join("blocked/inner"))?;
        fs::write(mount.join("merge/sub/added"), "new")?;
        fs::write(mount.join("merge/same"), "local")?;
        fs::write(mount.join("blocked/inner/draft"), "protected")?;
    }
    assert!(status(root)?.contains("4 unsynced folder(s)"));
    assert!(command(&["cache", "clear"]).status()?.success());
    {
        let _session = offline()?;
        assert!(mount.join("merge/sub").is_dir());
        assert_eq!(fs::read(mount.join("blocked/inner/draft"))?, b"protected");
    }
    fs::create_dir(remote.join("merge"))?;
    fs::write(remote.join("merge/other"), "unrelated")?;
    fs::write(remote.join("merge/same"), "theirs")?;
    fs::write(remote.join("blocked"), "remote file")?;
    let sync = || command(&["sync", "--local"]).arg(&remote).output();
    assert!(!sync()?.status.success());
    let report = status(root)?;
    assert!(report.contains("folder-conflict\t\"/blocked\""), "{report}");
    assert!(report.contains("folder-queued\t\"/blocked/inner\""));
    assert!(report.contains("queued\t\"/blocked/inner/draft\""));
    assert!(report.contains("conflict\t\"/merge/same\""));
    assert_eq!(fs::read(remote.join("blocked"))?, b"remote file");
    assert_eq!(fs::read(remote.join("merge/same"))?, b"theirs");
    assert_eq!(fs::read(remote.join("merge/other"))?, b"unrelated");
    assert_eq!(fs::read(remote.join("merge/sub/added"))?, b"new");
    {
        let _session = offline()?;
        assert_eq!(fs::read_dir(mount.join("merge"))?.count(), 3);
        assert_eq!(fs::read(mount.join("merge/same"))?, b"local");
        assert_eq!(fs::read(mount.join("blocked/inner/draft"))?, b"protected");
    }
    let rescue = root.join("rescued");
    assert!(
        command(&["rescue", "/merge/same"])
            .arg(&rescue)
            .status()?
            .success()
    );
    assert_eq!(fs::read(rescue)?, b"local");
    fs::rename(remote.join("blocked"), remote.join("moved"))?;
    assert!(sync()?.status.success());
    assert_eq!(fs::read(remote.join("blocked/inner/draft"))?, b"protected");
    assert_eq!(status(root)?, "0 unsynced file(s)\n");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn offline_conflict_preserves_both_versions_after_clear_and_rescue() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote");
    let mount = root.join("mnt");
    let cmd = |args: &[&str]| {
        let mut c = client(root);
        c.arg("--state").arg(root.join("state")).args(args);
        c
    };
    assert!(
        cmd(&["cache", "pin", "/notes", "--local"])
            .arg(&remote)
            .status()?
            .success()
    );
    {
        let mut c = cmd(&["mount", "--offline", "--write", "--write-back"]);
        c.arg(&mount);
        let _session = start_command(c, mount.clone())?;
        fs::write(mount.join("notes"), "offline version")?;
        fs::write(remote.join("notes"), "other device version")?;
    }
    assert!(status(root)?.contains("queued"));
    assert!(
        !cmd(&["sync", "--local"])
            .arg(&remote)
            .output()?
            .status
            .success()
    );
    assert!(status(root)?.contains("conflict"));
    assert!(cmd(&["cache", "clear"]).status()?.success());
    let rescued = root.join("rescued");
    assert!(cmd(&["rescue", "/notes"]).arg(&rescued).status()?.success());
    assert_eq!(fs::read(&rescued)?, b"offline version");
    assert_eq!(fs::read(remote.join("notes"))?, b"other device version");
    assert!(String::from_utf8(cmd(&["cache", "stats"]).output()?.stdout)?.contains("incomplete"));
    let _session = start_with_ttl(root, false, "3600")?;
    assert_eq!(fs::read(mount.join("notes"))?, b"other device version");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn monitor_can_inspect_an_editor_file_during_write_back_fsync() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let _session = start_cached(root)?;
    let path = root.join("mnt/.goutputstream-ABC123");
    let mut file = File::create(&path)?;
    file.write_all(b"edited")?;

    // Hold the journal writer so the save cannot complete until the monitor
    // has probed an unrelated path and inspected the editor's temporary file.
    let mut db = rusqlite::Connection::open(root.join("state/profiles/default/index.sqlite"))?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    std::thread::scope(|s| -> Result<()> {
        let save = s.spawn(|| file.sync_all());
        std::thread::sleep(Duration::from_millis(150));
        assert!(!root.join("mnt/.Trash").try_exists()?);
        assert_eq!(path.metadata()?.len(), 6);
        assert_eq!(fs::read(&path)?, b"edited");
        assert!(!save.is_finished());
        tx.rollback()?;
        save.join().unwrap()?;
        Ok(())
    })?;
    fs::rename(path, root.join("mnt/notes"))?;
    assert_eq!(fs::read(root.join("mnt/notes"))?, b"edited");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn write_back_combines_editor_saves_and_drains_on_exit() -> Result<()> {
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
    use std::mem::MaybeUninit;
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let notes = root.join("mnt/notes");
    let remote = root.join("remote/notes");
    {
        let _session = start_cached(root)?;
        let cancelled = root.join("mnt/.cancel");
        let details = client(root)
            .arg("--state")
            .arg(root.join("state"))
            .args(["status", "--details"])
            .output()?;
        let report = String::from_utf8(details.stdout)?;
        assert!(
            report.contains("Mounted for") && report.contains("Cached ranges:"),
            "{report}"
        );
        fs::write(&cancelled, "discard")?;
        fs::remove_file(&cancelled)?;
        let fd = inotify::init(CreateFlags::NONBLOCK)?;
        inotify::add_watch(
            &fd,
            root.join("mnt"),
            WatchFlags::MOVED_FROM | WatchFlags::MOVED_TO,
        )?;
        let mut buffer = [MaybeUninit::uninit(); 1024];
        let mut events = inotify::Reader::new(fd, &mut buffer);
        for (name, text) in [
            (".goutputstream-ABC123", "edit one"),
            (".goutputstream-DEF456", "edit two"),
        ] {
            let path = root.join("mnt").join(name);
            let mut file = File::create(&path)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            fs::rename(&path, &notes)?;
            // Nautilus's directory monitor relies on the kernel move pair.
            // Verify it arrives before the background upload.
            let from = events.next()?;
            assert!(from.events().contains(ReadFlags::MOVED_FROM));
            assert_eq!(from.file_name().unwrap().to_bytes(), name.as_bytes());
            let cookie = from.cookie();
            let to = events.next()?;
            assert!(to.events().contains(ReadFlags::MOVED_TO));
            assert_eq!(to.file_name().unwrap().to_bytes(), b"notes");
            assert_eq!(to.cookie(), cookie);
            assert!(!path.try_exists()?);
            assert_eq!(fs::read_dir(root.join("mnt"))?.count(), 1);
            assert_eq!(fs::read_to_string(&notes)?, text);
            assert_eq!(fs::read(&remote)?, b"before");
            let report = status(root)?;
            assert!(report.starts_with("1 unsynced file(s)\nqueued\t\"/notes\"\n"));
            assert!(report.contains("save and close it"), "{report}");
        }
    }
    assert_eq!(fs::read(&remote)?, b"edit two");
    assert_eq!(fs::read_dir(root.join("remote"))?.count(), 1);
    assert_eq!(status(root)?, "0 unsynced file(s)\n");
    let events = fs::read_to_string(root.join("events.log"))?;
    assert_eq!(events.matches("upload committed").count(), 1);
    assert!(events.contains("OneDrive stopped: 0 unsynced files"));
    assert!(events.contains("write-back creation cancelled"));
    assert_eq!(events.matches("write-back retargeted").count(), 2);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn uploaded_replacement_is_local_before_dispatch_and_survives_a_crash() -> Result<()> {
    for conflict in [false, true] {
        let tmp = write_back_fixture()?;
        let root = tmp.path();
        let remote = root.join("remote");
        let mount = root.join("mnt");
        let mut session = start_cached(root)?;
        fs::write(mount.join("temp"), b"saved")?;
        pilvora::sync_now(&root.join("state"))?;
        wait_status(root, "0 unsynced file(s)", 1)?;
        assert_eq!(fs::read(remote.join("temp"))?, b"saved");
        let old = File::open(mount.join("notes"))?;
        let source = File::open(mount.join("temp"))?;
        fs::rename(mount.join("temp"), mount.join("notes"))?;
        assert!(!mount.join("temp").try_exists()?);
        assert_eq!(fs::read(mount.join("notes"))?, b"saved");
        assert_eq!(
            source.metadata()?.ino(),
            mount.join("notes").metadata()?.ino()
        );
        let mut buf = [0; 6];
        old.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"before");
        assert_eq!(fs::read(remote.join("notes"))?, b"before");
        assert_eq!(fs::read(remote.join("temp"))?, b"saved");
        session.child.kill()?;
        session.child.wait()?;
        drop(old);
        drop(source);
        if conflict {
            fs::write(remote.join("notes"), b"other device")?;
        }
        {
            let _session = start_cached(root).inspect_err(|_| {
                let _ = Command::new("fusermount3").arg("-uz").arg(&mount).status();
            })?;
            wait_status(
                root,
                if conflict {
                    "move-conflict"
                } else {
                    "0 unsynced file(s)"
                },
                1,
            )?;
            assert_eq!(fs::read(mount.join("notes"))?, b"saved");
        }
        if conflict {
            assert_eq!(fs::read(remote.join("notes"))?, b"other device");
            assert_eq!(fs::read(remote.join("temp"))?, b"saved");
        } else {
            assert_eq!(fs::read(remote.join("notes"))?, b"saved");
            assert!(!remote.join("temp").try_exists()?);
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn editor_replacement_survives_crash_before_upload() -> Result<()> {
    for competing_edit in [false, true] {
        let tmp = write_back_fixture()?;
        let root = tmp.path();
        let mount = root.join("mnt");
        let notes = mount.join("notes");
        let temp = mount.join(".goutputstream-ABC123");
        let remote = root.join("remote/notes");
        // Prime the listing and contents, then prevent any upload race.
        assert!(
            client(root)
                .arg("--state")
                .arg(root.join("state"))
                .args(["cache", "pin", "/notes", "--local"])
                .arg(root.join("remote"))
                .status()?
                .success()
        );
        let mut cmd = client(root);
        cmd.arg("--state")
            .arg(root.join("state"))
            .args(["mount", "--offline", "--write", "--write-back"])
            .arg(&mount);
        let mut offline = start_command(cmd, mount.clone())?;
        let reader = File::open(&notes)?;
        let mut writer = File::create(&temp)?;
        writer.write_all(b"local revision")?;
        writer.sync_all()?;
        fs::rename(&temp, &notes)?;
        let mut original = [0; 6];
        reader.read_exact_at(&mut original, 0)?;
        assert_eq!(&original, b"before");
        // Skip close and graceful queue draining after the acknowledged rename.
        offline.child.kill()?;
        offline.child.wait()?;
        drop(writer);
        drop(reader);
        assert_eq!(fs::read(&remote)?, b"before");
        if competing_edit {
            fs::write(&remote, b"other device revision")?;
        }
        {
            let _session = start_cached(root).inspect_err(|_| {
                let _ = Command::new("fusermount3").arg("-uz").arg(&mount).status();
            })?;
            assert_eq!(fs::read(&notes)?, b"local revision");
            assert!(!temp.try_exists()?);
            // Require recovery during the session, before shutdown drains the queue.
            let expected = if competing_edit {
                "conflict"
            } else {
                "0 unsynced file(s)"
            };
            wait_status(root, expected, 1)?;
        }
        assert_eq!(fs::read_dir(root.join("remote"))?.count(), 1);
        if competing_edit {
            assert!(status(root)?.contains("conflict"));
            let rescued = root.join("rescued");
            assert!(
                client(root)
                    .arg("--state")
                    .arg(root.join("state"))
                    .args(["rescue", "/notes"])
                    .arg(&rescued)
                    .status()?
                    .success()
            );
            assert_eq!(fs::read(rescued)?, b"local revision");
            assert_eq!(fs::read(&remote)?, b"other device revision");
        } else {
            assert_eq!(fs::read(&remote)?, b"local revision");
        }
        assert_eq!(status(root)?, "0 unsynced file(s)\n");
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn write_back_recovers_the_last_fsync_after_a_crash() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let path = root.join("mnt/new");
    let remote = root.join("remote/new");
    let mut first = start_cached(root)?;
    let mut writer = File::create(&path)?;
    writer.write_all(b"one")?;
    writer.sync_all()?;
    writer.write_all(b" two")?;
    writer.sync_all()?;
    writer.write_all(b" unfinished")?;
    first.child.kill()?;
    first.child.wait()?;
    drop(writer);
    let _session = start_cached(root).inspect_err(|_| {
        let _ = Command::new("fusermount3")
            .arg("-uz")
            .arg(root.join("mnt"))
            .status();
    })?;
    assert_eq!(fs::read(&path)?, b"one two");
    assert!(fs::read_dir(root.join("mnt"))?.any(|e| e.unwrap().file_name() == "new"));
    let start = Instant::now();
    while !remote.try_exists()? {
        ensure!(
            start.elapsed() < Duration::from_secs(8),
            "Upload was not resumed"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(fs::read(&remote)?, b"one two");
    assert_eq!(fs::read(&path)?, b"one two");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shutdown_reports_conflict_during_drain() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    {
        let _session = start_cached(root)?;
        fs::write(root.join("mnt/notes"), b"local")?;
        fs::write(root.join("remote/notes"), b"remote change")?;
    }
    let log = fs::read_to_string(root.join("events.log"))?;
    assert!(log.contains("OneDrive stopped: 1 unsynced file(s) remain (1 in conflict)"));
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn write_back_preserves_remote_and_local_versions_on_conflict() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let notes = root.join("mnt/notes");
    let remote = root.join("remote/notes");
    {
        let _session = start_cached(root)?;
        fs::write(&notes, b"local")?;
        fs::write(&remote, b"remote change")?;
        let start = Instant::now();
        while !status(root)?.contains("conflict") {
            ensure!(
                start.elapsed() < Duration::from_secs(8),
                "Expected a conflict"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(fs::read(&notes)?, b"local");
        assert!(fs::write(&notes, b"lost").is_err());
        assert!(fs::remove_file(&notes).is_err());
    }
    assert!(status(root)?.contains("conflict"));
    assert_eq!(fs::read(&remote)?, b"remote change");
    let log = fs::read_to_string(root.join("events.log"))?;
    assert!(log.contains("1 in conflict, 0 other"));
    assert!(log.contains("OneDrive stopped: 1 unsynced file(s) remain"));
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn restart_disconnected_mount() -> Result<()> {
    let tmp = tempfile::Builder::new().prefix("restart test ").tempdir()?;
    let root = tmp.path();
    let mount = root.join("mnt");
    fs::create_dir(&mount)?;
    fs::create_dir(root.join("remote"))?;
    fs::write(root.join("remote/notes"), "test")?;
    let mut first = start(root, false)?;
    first.child.kill()?;
    first.child.wait()?;
    assert_eq!(
        mount
            .read_dir()
            .and_then(|mut entries| entries.next().transpose())
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOTCONN)
    );
    let _session = start(root, false).inspect_err(|_| {
        let _ = Command::new("fusermount3").arg("-uz").arg(&mount).status();
    })?;
    assert_eq!(fs::read_to_string(mount.join("notes"))?, "test");

    // A second client with a different state directory must not detach it.
    let second = client(root)
        .arg("--state")
        .arg(root.join("second"))
        .arg("mount")
        .arg(&mount)
        .arg("--local")
        .arg(root.join("remote"))
        .output()?;
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("Already mounted"));
    assert_eq!(fs::read_to_string(mount.join("notes"))?, "test");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn interrupt_unmounts_before_exiting() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir(root.join("mnt"))?;
    fs::create_dir(root.join("remote"))?;
    fs::write(root.join("remote/notes"), "test")?;
    let mut session = start(root, false)?;
    let result = Command::new("kill")
        .arg("-INT")
        .arg(session.child.id().to_string())
        .status()?;
    assert!(result.success());
    let start = Instant::now();
    while session.child.try_wait()?.is_none() {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "Signal did not shut down client"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(session.child.wait()?.success());
    assert!(!session.mount.join("notes").try_exists()?);
    let log = fs::read_to_string(root.join("events.log"))?;
    assert!(log.contains("requesting unmount"));
    assert!(log.contains("FUSE disconnected"));
    assert!(log.contains("OneDrive stopped: 0 unsynced files"));
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn update_checks_open_handles_before_replacing_the_service() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    for dir in [
        "remote",
        "mnt",
        "config/systemd/user",
        "config/pilvora/profiles",
    ] {
        fs::create_dir_all(root.join(dir))?;
    }
    fs::write(root.join("remote/notes"), "test")?;
    let session = start(root, false)?;
    let config = root.join("config/pilvora/profiles/default.toml");
    fs::write(&config, "mountpoint = '~/mnt'\nlocal = '~/remote'\n")?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    let unit = root.join("config/systemd/user/pilvora@default.service");
    let marker = "# Managed by pilvora service install\n";
    fs::write(&unit, marker)?;
    let ctl = root.join("systemctl");
    fs::write(
        &ctl,
        r#"#!/bin/sh
echo "$@" >> "$HOME/calls"
case "$3" in
    --property=MainPID) echo "$SERVICE_PID" ;;
    *) echo active ;;
esac
"#,
    )?;
    fs::set_permissions(&ctl, fs::Permissions::from_mode(0o700))?;
    let update = |pid: u32| {
        client(root)
            .env("PATH", root)
            .env("SERVICE_PID", pid.to_string())
            .args(["service", "update"])
            .output()
    };
    let wrong = update(std::process::id())?;
    assert!(!wrong.status.success());
    assert!(String::from_utf8(wrong.stderr)?.contains("does not belong to this service"));
    assert_eq!(fs::read_to_string(&unit)?, marker);
    assert!(!fs::read_to_string(root.join("calls"))?.contains("restart"));
    let reader = File::open(session.mount.join("notes"))?;
    let busy = update(session.child.id())?;
    assert!(!busy.status.success());
    let warning = String::from_utf8(busy.stderr)?;
    assert!(
        warning.contains(&format!("PID {}", std::process::id())),
        "{warning}"
    );
    assert!(!warning.contains("notes"));
    assert_eq!(fs::read_to_string(&unit)?, marker);
    assert!(!fs::read_to_string(root.join("calls"))?.contains("restart"));
    drop(reader);
    let ready = update(session.child.id())?;
    assert!(
        ready.status.success(),
        "{}",
        String::from_utf8_lossy(&ready.stderr)
    );
    assert!(
        fs::read_to_string(root.join("calls"))?
            .contains("--user --no-pager try-restart pilvora@default.service")
    );
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shutdown_reports_detached_working_directory_and_open_file() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let mut session = start_cached(root)?;
    let reader = File::open(session.mount.join("notes"))?;
    // Keep a second process inside the mount until we close its stdin.
    let mut holder = Command::new("cat")
        .current_dir(&session.mount)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(session.child.id().to_string())
            .status()?
            .success()
    );
    let start = Instant::now();
    let report = loop {
        let log = fs::read_to_string(root.join("events.log"))?;
        if (log.contains("working directory;") && log.contains("open file or directory;"))
            || start.elapsed() > Duration::from_secs(8)
        {
            break log;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(session.child.try_wait()?.is_none());
    drop(reader);
    assert!(holder.wait()?.success());
    assert!(report.contains(&format!("PID {}", holder.id())), "{report}");
    assert!(
        report.contains(&format!("PID {}", std::process::id())),
        "{report}"
    );
    assert!(report.contains("cd ~"));
    assert!(!report.contains("notes"));
    let start = Instant::now();
    while session.child.try_wait()?.is_none() {
        ensure!(
            start.elapsed() < Duration::from_secs(5),
            "Still waiting after handles closed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(session.child.wait()?.success());
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn kernel_mount() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let r = root.join("remote");
    let state = root.join("state/profiles/default");
    fs::create_dir(&m)?;
    fs::create_dir(&r)?;
    fs::write(r.join("notes"), "initial")?;
    {
        let _session = start(root, false)?;
        assert_eq!(fs::read_dir(&m)?.count(), 1);
        assert_eq!(fs::read_dir(state.join("files"))?.count(), 0);
        assert_eq!(fs::read_to_string(m.join("notes"))?, "initial");
        assert_eq!(fs::read_dir(state.join("files"))?.count(), 1);
        assert!(fs::write(m.join("notes"), "denied").is_err());
        assert!(fs::rename(m.join("notes"), m.join("other")).is_err());
        assert!(fs::remove_file(m.join("notes")).is_err());
    }
    fs::write(r.join("notes"), "online change")?;
    {
        let _session = start(root, true)?;
        assert_eq!(fs::read_to_string(m.join("notes"))?, "online change");
        fs::create_dir(m.join("dir"))?;
        let mut f = File::create(m.join("dir/new"))?;
        f.write_all(b"hello")?;
        f.sync_all()?;
        assert_eq!(fs::read_to_string(r.join("dir/new"))?, "hello");
        drop(f);
        fs::write(m.join("notes"), "local")?;
        assert_eq!(fs::read_to_string(r.join("notes"))?, "local");
        let mut writer = OpenOptions::new().append(true).open(m.join("notes"))?;
        writer.write_all(b" edit")?;
        fs::write(r.join("notes"), "concurrent")?;
        assert!(writer.sync_all().is_err());
    }
    assert_eq!(fs::read_to_string(r.join("notes"))?, "concurrent");
    {
        let _session = start(root, true)?;
        let _reader = File::open(m.join("notes"))?;
        assert!(File::create(m.join("notes")).is_err());
        assert_eq!(fs::read_to_string(m.join("notes"))?, "local edit");
        assert!(fs::rename(m.join("notes"), m.join("hidden")).is_err());
        assert!(fs::rename(m.join("dir/new"), m.join("notes")).is_err());
        assert!(fs::remove_file(m.join("notes")).is_err());
        assert_eq!(fs::read_to_string(r.join("dir/new"))?, "hello");
    }
    let saved = root.join("saved");
    let status = client(root)
        .arg("--state")
        .arg(root.join("state"))
        .args(["rescue", "/notes"])
        .arg(&saved)
        .status()?;
    assert!(status.success());
    assert_eq!(fs::read_to_string(saved)?, "local edit");
    let log = fs::read_to_string(root.join("events.log"))?;
    assert!(log.contains("range miss offset=0 bytes=7"));
    assert!(log.contains("upload conflict"));
    assert!(!log.contains("notes"));
    assert!(!log.contains("local edit"));
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn immediate_writer_reopens_preserve_the_single_writer_rule() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir(root.join("mnt"))?;
    fs::create_dir(root.join("remote"))?;
    let remote = root.join("remote/notes");
    fs::write(&remote, "")?;
    let _session = start_with_ttl(root, true, "60")?;
    let open = || OpenOptions::new().append(true).open(root.join("mnt/notes"));
    let mut held = open()?;
    held.write_all(b"a")?;
    held.sync_all()?;
    assert_eq!(open().unwrap_err().raw_os_error(), Some(libc::EBUSY));
    drop(held);
    for _ in 0..16 {
        open()?.write_all(b"b")?;
    }
    assert_eq!(fs::read_to_string(remote)?, format!("a{}", "b".repeat(16)));
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn rename_and_move_preserve_open_handles_and_inodes() -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let r = root.join("remote");
    fs::create_dir(&m)?;
    fs::create_dir_all(r.join("dir"))?;
    let mut bytes = vec![0; 1024 * 1024];
    bytes[0] = 42;
    bytes[900_000] = 78;
    fs::write(r.join("notes"), bytes)?;
    fs::write(r.join("dir/existing"), "original")?;
    let _session = start_with_ttl(root, true, "60")?;
    let reader = File::open(m.join("notes"))?;
    assert!(rustix::fs::statvfs(&m)?.f_blocks > 0);
    assert_eq!(
        fs::remove_dir(m.join("dir")).unwrap_err().raw_os_error(),
        Some(libc::ENOTEMPTY)
    );
    fs::create_dir(m.join("empty"))?;
    fs::remove_dir(m.join("empty"))?;
    assert!(!r.join("empty").exists());
    let ino = reader.metadata()?.ino();
    let mut buf = [0];
    reader.read_exact_at(&mut buf, 0)?;
    assert_eq!(buf, [42]);
    assert_eq!(
        renameat_with(
            CWD,
            m.join("notes"),
            CWD,
            m.join("dir/existing"),
            RenameFlags::NOREPLACE
        ),
        Err(rustix::io::Errno::EXIST)
    );
    assert_eq!(fs::read(r.join("dir/existing"))?, b"original");
    let moved = m.join("dir/Notes #1");
    renameat_with(CWD, m.join("notes"), CWD, &moved, RenameFlags::NOREPLACE)?;
    assert!(!m.join("notes").try_exists()?);
    assert_eq!(moved.metadata()?.ino(), ino);
    assert_eq!(r.join("dir/Notes #1").metadata()?.len(), 1024 * 1024);
    reader.read_exact_at(&mut buf, 900_000)?;
    assert_eq!(buf, [78]);
    let reader2 = File::open(&moved)?;
    reader2.read_exact_at(&mut buf, 0)?;
    assert_eq!(buf, [42]);
    let log = fs::read_to_string(root.join("events.log"))?;
    assert!(log.contains("range hit offset=0"));
    assert!(!log.contains("cache miss download=true"));
    assert!(fs::rename(m.join("dir"), m.join("busy")).is_err());
    drop(reader2);
    drop(reader);

    let mut writer = File::create(m.join("notes"))?;
    assert_ne!(writer.metadata()?.ino(), ino);
    writer.write_all(b"first")?;
    fs::rename(m.join("notes"), m.join("Notes"))?;
    writer.write_all(b" second")?;
    writer.sync_all()?;
    assert_eq!(fs::read(r.join("Notes"))?, b"first second");
    assert!(!r.join("notes").try_exists()?);
    fs::rename(m.join("dir"), m.join("folder"))?;
    assert_eq!(m.join("folder/Notes #1").metadata()?.ino(), ino);
    assert!(!m.join("dir").try_exists()?);
    fs::rename(m.join("folder/existing"), m.join("returned"))?;
    assert_eq!(fs::read(r.join("returned"))?, b"original");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn editor_replace_and_unlink_keep_old_readers_isolated() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let r = root.join("remote");
    fs::create_dir(&m)?;
    fs::create_dir(&r)?;
    fs::write(r.join("notes"), "before")?;
    let _session = start_with_ttl(root, true, "60")?;
    let notes = m.join("notes");
    let temp = m.join(".save.tmp");
    let old = File::open(&notes)?;
    let mut pending = File::create(&temp)?;
    pending.set_permissions(old.metadata()?.permissions())?;
    assert!(
        pending
            .set_permissions(fs::Permissions::from_mode(0o644))
            .is_err()
    );
    pending.write_all(b"edited")?;
    fs::rename(&temp, &notes)?;
    assert!(!temp.try_exists()?);
    assert_eq!(fs::read(r.join("notes"))?, b"edited");
    assert_eq!(notes.metadata()?.ino(), pending.metadata()?.ino());
    assert_ne!(notes.metadata()?.ino(), old.metadata()?.ino());
    let mut buf = [0; 6];
    old.read_exact_at(&mut buf, 0)?;
    assert_eq!(&buf, b"before");
    pending.write_all(b"!")?;
    pending.sync_all()?;
    assert_eq!(fs::read(r.join("notes"))?, b"edited!");
    assert!(fs::remove_file(&notes).is_err());
    drop(pending);
    drop(old);
    let reader = File::open(&notes)?;
    fs::remove_file(&notes)?;
    assert!(!notes.try_exists()?);
    assert!(!r.join("notes").try_exists()?);
    fs::write(&notes, "reused")?;
    reader.read_exact_at(&mut buf, 0)?;
    assert_eq!(&buf, b"edited");
    assert_eq!(fs::read(&notes)?, b"reused");
    fs::write(&temp, "closed save")?;
    fs::rename(&temp, &notes)?;
    assert_eq!(fs::read(&notes)?, b"closed save");
    assert_eq!(fs::read(r.join("notes"))?, b"closed save");
    assert!(!r.join(".save.tmp").try_exists()?);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn remote_changes_and_unsynced_children_block_mutations() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let m = root.join("mnt");
    let r = root.join("remote");
    fs::create_dir(&m)?;
    fs::create_dir_all(r.join("dir_%"))?;
    fs::write(r.join("notes"), "old")?;
    fs::write(r.join("temp"), "save")?;
    fs::write(r.join("dir_%/draft"), "initial")?;
    let _session = start_with_ttl(root, true, "60")?;
    let notes = m.join("notes");
    let temp = m.join("temp");
    let _original = File::open(&notes)?;
    fs::write(r.join("notes"), "another device")?;
    assert!(fs::rename(&temp, &notes).is_err());
    assert!(fs::remove_file(&notes).is_err());
    assert_eq!(fs::read(r.join("notes"))?, b"another device");
    assert_eq!(fs::read(r.join("temp"))?, b"save");
    let mut writer = File::create(m.join("dir_%/draft"))?;
    writer.write_all(b"pending")?;
    fs::write(r.join("dir_%/draft"), "remote version")?;
    assert!(writer.sync_all().is_err());
    drop(writer);
    assert!(fs::rename(m.join("dir_%"), m.join("hidden")).is_err());
    assert_eq!(fs::read(m.join("dir_%/draft"))?, b"pending");
    assert_eq!(fs::read(r.join("dir_%/draft"))?, b"remote version");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn preview_then_edit() -> Result<()> {
    const HEADER: u64 = 16 * 1024;
    const BLOCK: u64 = 256 * 1024;
    const SIZE: u64 = 32 * 1024 * 1024;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let mount = root.join("mnt");
    let remote = root.join("remote");
    fs::create_dir(&mount)?;
    fs::create_dir(&remote)?;
    fs::write(remote.join("notes"), "ready")?;
    let path = mount.join("document.pdf");
    let source = remote.join("document.pdf");
    let f = File::create(&source)?;
    f.set_len(SIZE)?;
    f.write_all_at(b"%PDF", 0)?;
    f.write_all_at(b"body", SIZE / 2)?;
    f.write_all_at(b"%EOF", SIZE - 4)?;
    drop(f);

    let cached_bytes = || -> Result<u64> {
        let mut sum = 0;
        for entry in fs::read_dir(root.join("state/profiles/default/files"))? {
            sum += entry?.metadata()?.len();
        }
        Ok(sum)
    };
    let mut buf = [0; 4];
    {
        let _session = start(root, false)?;
        let reader = File::open(&path)?;
        assert_eq!(reader.metadata()?.len(), SIZE);
        assert_eq!(cached_bytes()?, 0);
        reader.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"%PDF");
        assert_eq!(cached_bytes()?, HEADER);
        reader.read_exact_at(&mut buf, SIZE - 4)?;
        assert_eq!(&buf, b"%EOF");
        assert_eq!(cached_bytes()?, HEADER + BLOCK);
        assert_eq!(reader.read_at(&mut buf, SIZE)?, 0);
    }
    {
        let _session = start(root, true)?;
        let reader = File::open(&path)?;
        reader.read_exact_at(&mut buf, SIZE - 4)?;
        assert_eq!(&buf, b"%EOF");
        let log = fs::read_to_string(root.join("events.log"))?;
        assert_eq!(log.matches("range miss").count(), 2);
        assert!(log.contains("range hit"));

        let writer = OpenOptions::new().write(true).open(&path)?;
        writer.write_all_at(b"edit", 0)?;
        reader.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"edit");
        writer.sync_all()?;
        assert_eq!(cached_bytes()?, SIZE);
    }
    let f = File::open(source)?;
    f.read_exact_at(&mut buf, SIZE / 2)?;
    assert_eq!(&buf, b"body");
    f.read_exact_at(&mut buf, SIZE - 4)?;
    assert_eq!(&buf, b"%EOF");
    Ok(())
}

#[test]
fn mount_link_rejects_untrusted_input_without_using_profile_state() -> Result<()> {
    use std::process::Stdio;
    let tmp = tempfile::tempdir()?;
    let mount = tmp.path().join("mount");
    fs::create_dir(&mount)?;
    let mut child = client(tmp.path())
        .env("TMPDIR", tmp.path())
        .arg("mount-link")
        .arg(&mount)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"https://1drv.ms.example.invalid/secret\n")?;
    let result = child.wait_with_output()?;
    let err = String::from_utf8(result.stderr)?;
    assert!(!result.status.success());
    assert!(err.contains("Expected an HTTPS"), "{err}");
    assert!(!err.contains("secret"));
    assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    for flag in ["--write", "--write-back", "--offline", "--remember"] {
        assert!(
            !client(tmp.path())
                .arg("mount-link")
                .arg(&mount)
                .arg(flag)
                .output()?
                .status
                .success()
        );
    }
    Ok(())
}

#[test]
fn explicit_sync_requests_write_access_without_changing_read_only_link_profile() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("config/pilvora/profiles/shared.toml");
    fs::create_dir_all(config.parent().unwrap())?;
    let original =
        "mode = 'read-only'\n[link_target]\ndrive='owner'\nfolder='folder'\nuser='reader'\n";
    fs::write(&config, original)?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;

    // Stop at authentication without touching the keyring or contacting Graph.
    let mount = tmp.path().join("mount");
    fs::create_dir(&mount)?;
    for (command, writable) in [("sync", true), ("mount", false)] {
        let mut cmd = client(tmp.path());
        cmd.args([
            "--profile",
            "shared",
            "--verbose",
            command,
            "--non-interactive",
            "--no-remember",
        ]);
        if command == "mount" {
            cmd.arg(&mount);
        }
        let result = cmd.output()?;
        assert!(!result.status.success());
        let stderr = String::from_utf8(result.stderr)?;
        assert!(stderr.contains(&format!("writable={writable}")), "{stderr}");
        assert!(stderr.contains("No remembered sign-in"), "{stderr}");
    }
    assert_eq!(fs::read_to_string(config)?, original);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn acknowledged_parallel_timestamps_survive_a_crash() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let mount = root.join("mnt");
    let remote = root.join("remote");
    let files: Vec<_> = (0..8)
        .map(|i| {
            (
                format!("note-{i}"),
                std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + i),
            )
        })
        .collect();
    for (name, _) in &files {
        fs::write(remote.join(name), b"original")?;
    }
    // Populate the listing first. Offline mode keeps every acknowledged
    // timestamp local until the forced exit, regardless of worker timing.
    drop(start_cached(root)?);
    let mut cmd = client(root);
    cmd.arg("--state")
        .arg(root.join("state"))
        .args(["mount", "--offline", "--write", "--write-back"])
        .arg(&mount);
    let mut offline = start_command(cmd, mount.clone())?;
    std::thread::scope(|scope| -> Result<()> {
        let mount = &mount;
        let edits: Vec<_> = files
            .iter()
            .map(|(name, stamp)| {
                scope.spawn(move || File::open(mount.join(name))?.set_modified(*stamp))
            })
            .collect();
        for edit in edits {
            edit.join().unwrap()?;
        }
        Ok(())
    })?;
    offline.child.kill()?;
    offline.child.wait()?;
    let session = start_cached(root).inspect_err(|_| {
        let _ = Command::new("fusermount3").arg("-uz").arg(&mount).status();
    })?;
    drop(session);
    for (name, stamp) in files {
        assert_eq!(remote.join(&name).metadata()?.modified()?, stamp);
        assert_eq!(fs::read(remote.join(name))?, b"original");
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn standalone_timestamp_is_local_until_sync_and_folds_into_content() -> Result<()> {
    let tmp = write_back_fixture()?;
    let root = tmp.path();
    let remote = root.join("remote/notes");
    let path = root.join("mnt/notes");
    let _session = start_cached(root)?;
    let stamp = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_001);
    let original = remote.metadata()?.modified()?;
    let file = File::open(&path)?;
    file.set_modified(stamp)?;
    assert_eq!(path.metadata()?.modified()?, stamp);
    assert_eq!(remote.metadata()?.modified()?, original);
    let state = root.join("state/profiles/default");
    assert_eq!(pilvora::sync_now(&state)?, 1);
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(remote.metadata()?.modified()?, stamp);
    file.set_modified(std::time::UNIX_EPOCH)?;
    drop(file);
    fs::write(&path, b"updated")?;
    File::open(&path)?.set_modified(stamp)?;
    assert!(pilvora::cache::Cache::live_report(&state)?.times.is_empty());
    assert_eq!(pilvora::sync_now(&state)?, 1);
    wait_status(root, "0 unsynced file(s)", 1)?;
    assert_eq!(fs::read(&remote)?, b"updated");
    assert_eq!(remote.metadata()?.modified()?, stamp);
    Ok(())
}

#[cfg(feature = "local-bench")]
#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn foreground_logging_separates_remote_time_and_optional_basenames() -> Result<()> {
    for names in [false, true] {
        let tmp = write_back_fixture()?;
        let root = tmp.path();
        let mount = root.join("mnt");
        let log = root.join("events.log");
        let dir = root.join("remote/private-parent");
        fs::create_dir(&dir)?;
        fs::write(dir.join("sample.lock"), "saved")?;
        let mut cmd = client(root);
        cmd.env_remove("PILVORA_LOG_FILENAMES")
            .env("PILVORA_BENCH_DELAY_MS", "40")
            .arg("--state")
            .arg(root.join("state"))
            .arg("--log-file")
            .arg(&log)
            .arg("mount")
            .arg(&mount)
            .arg("--local")
            .arg(root.join("remote"))
            .args(["--write", "--ttl", "60"]);
        if names {
            cmd.env("PILVORA_LOG_FILENAMES", "1");
        }
        let session = start_command(cmd, mount.clone())?;
        let folder = mount.join("private-parent");
        fs::rename(folder.join("sample.lock"), folder.join("sample"))?;
        drop(session);
        let events = fs::read_to_string(log)?;
        let rename = events
            .lines()
            .find(|s| s.contains("foreground op=rename "))
            .unwrap();
        assert!(rename.contains("remote_rename_ms="));
        assert!(!rename.contains("private-parent"));
        assert_eq!(rename.contains(r#"name="sample.lock" to="sample""#), names);
        assert!(events.lines().any(|s| s.contains("listing_fetch_ms=")));
        if !names {
            assert!(!events.contains("sample.lock"));
            assert!(!events.contains("private-parent"));
        }
    }
    Ok(())
}
